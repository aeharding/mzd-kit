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
    format_eta_secs, split_os_name_version, CompleteKind, DefaultOsChoice, ErrorScreenKind,
    MenuState, ProgressKind, ReturnScreen, Screen, DEFAULT_UNNAMED_OS, FIRST_INSTALL_STEPS,
    INSTALL_STEPS, UNINSTALL_STEPS, UPGRADE_STEPS,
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
pub const COL_DANGER_VER_FOCUS: u32 = 0x00fe_caca;
pub const COL_WHITE: u32 = 0x00ff_ffff;
pub const COL_AMBER: u32 = 0x00f5_9e0b;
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
const INLINE_VER_GAP: i32 = 10;
/// Amber scratch-drive guidance line shown on `ConfirmUninstall` when no 3 GB USB drive is plugged.
pub const UNINSTALL_NEED_USB_TEXT: &str = "Plug in a USB drive (3 GB free) for temporary backup.";

const FOOTER_TEXT: &str = "Rotate  \u{00b7}  OK  \u{00b7}  Back";
const FOOTER_FAV_LEFT: &str = "Rotate  \u{00b7}  OK  \u{00b7}  ";
const FOOTER_FAV_RIGHT: &str = " Default  \u{00b7}  Back";

/// Rotation interval for optional OS-sourced install tips during multi-minute installs (seconds).
pub const INSTALL_TIP_ROTATE_SECS: u64 = 15;

/// Select the active OS-sourced install tip index and text for `elapsed_secs` (rotates every 15 s).
/// Returns `None` whenever the OS bundle supplied no tips (keeping Layer-1 `mzd-boot` OS-agnostic).
pub fn select_install_progress_tip(tips: &[String], elapsed_secs: u64) -> Option<(usize, &str)> {
    if tips.is_empty() {
        return None;
    }
    let idx = ((elapsed_secs / INSTALL_TIP_ROTATE_SECS) % (tips.len() as u64)) as usize;
    Some((idx, tips[idx].as_str()))
}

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

    /// Crisp 4×4 supersampled vector right arrow (`→`, `16 px` width) aligned to Inter 22px baseline.
    pub fn draw_right_arrow(&mut self, x: i32, baseline_y: i32, color: u32) -> i32 {
        let w = 16i32;
        let cy = baseline_y as f32 - 7.5;
        let hw = 0.90f32;
        let hw2 = hw * hw;
        let y_min = (cy - 6.0).floor() as i32;
        let y_max = (cy + 6.0).ceil() as i32;
        let shaft_ax = x as f32 + 0.9;
        let shaft_bx = x as f32 + 14.1;
        let tip_x = x as f32 + 14.6;
        let wing_x = x as f32 + 9.8;
        let wing_dy = 4.4f32;
        for py in y_min..=y_max {
            for px in x..(x + w) {
                let mut hits = 0u32;
                for sy in 0..4 {
                    let fy = py as f32 + (sy as f32 + 0.5) * 0.25;
                    for sx in 0..4 {
                        let fx = px as f32 + (sx as f32 + 0.5) * 0.25;
                        let d_shaft = dist2_point_seg(fx, fy, shaft_ax, cy, shaft_bx, cy);
                        let d_top = dist2_point_seg(fx, fy, wing_x, cy - wing_dy, tip_x, cy);
                        let d_bot = dist2_point_seg(fx, fy, wing_x, cy + wing_dy, tip_x, cy);
                        if d_shaft <= hw2 || d_top <= hw2 || d_bot <= hw2 {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    let alpha = ((hits * 255 + 8) / 16) as u8;
                    self.blend_pixel(px, py, color, alpha);
                }
            }
        }
        w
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
fn dist2_point_seg(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let len2 = abx * abx + aby * aby;
    let t = if len2 > 0.0 {
        (((px - ax) * abx + (py - ay) * aby) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = px - (ax + t * abx);
    let dy = py - (ay + t * aby);
    dx * dx + dy * dy
}

fn fit_os_inline_parts(
    primary_font: &FontStrike,
    head: &str,
    version: Option<&str>,
    suffix: Option<&str>,
    max_w: i32,
) -> (String, Option<String>, Option<String>) {
    let ver = version.map(str::trim).filter(|s| !s.is_empty());
    let suf = suffix.map(str::trim).filter(|s| !s.is_empty());
    let suf_reserve = suf
        .map(|s| INLINE_VER_GAP + Canvas::measure_text(primary_font, s))
        .unwrap_or(0);
    let ver_fit = ver.map(|v| {
        let ver_budget = (max_w - suf_reserve - 60).max(40);
        Canvas::fit_text(&INTER_REG_22, v, ver_budget)
    });
    let ver_reserve = ver_fit
        .as_deref()
        .map(|v| INLINE_VER_GAP + Canvas::measure_text(&INTER_REG_22, v))
        .unwrap_or(0);
    let head_budget = (max_w - ver_reserve - suf_reserve).max(40);
    let head_fit = Canvas::fit_text(primary_font, head, head_budget);
    (head_fit, ver_fit, suf.map(ToString::to_string))
}

fn measure_os_inline_parts(
    primary_font: &FontStrike,
    head: &str,
    version: Option<&str>,
    suffix: Option<&str>,
) -> i32 {
    let mut w = Canvas::measure_text(primary_font, head);
    if let Some(v) = version {
        w += INLINE_VER_GAP + Canvas::measure_text(&INTER_REG_22, v);
    }
    if let Some(s) = suffix {
        w += INLINE_VER_GAP + Canvas::measure_text(primary_font, s);
    }
    w
}

#[allow(clippy::too_many_arguments)]
fn draw_os_inline_baseline(
    c: &mut Canvas,
    primary_font: &FontStrike,
    x: i32,
    baseline_y: i32,
    primary_col: u32,
    ver_col: u32,
    head: &str,
    version: Option<&str>,
    suffix: Option<&str>,
) {
    let mut pen_x = x;
    c.draw_text_baseline(primary_font, pen_x, baseline_y, primary_col, head);
    pen_x += Canvas::measure_text(primary_font, head);
    if let Some(v) = version {
        pen_x += INLINE_VER_GAP;
        c.draw_text_baseline(&INTER_REG_22, pen_x, baseline_y, ver_col, v);
        pen_x += Canvas::measure_text(&INTER_REG_22, v);
    }
    if let Some(s) = suffix {
        pen_x += INLINE_VER_GAP;
        c.draw_text_baseline(primary_font, pen_x, baseline_y, primary_col, s);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_os_inline_vcenter(
    c: &mut Canvas,
    primary_font: &FontStrike,
    x: i32,
    y0: i32,
    h: i32,
    max_w: i32,
    primary_col: u32,
    ver_col: u32,
    head: &str,
    version: Option<&str>,
    suffix: Option<&str>,
) {
    let (head_fit, ver_fit, suf_fit) =
        fit_os_inline_parts(primary_font, head, version, suffix, max_w);
    let cap_h = ((i32::from(primary_font.px) * 73) + 50) / 100;
    let baseline = y0 + (h + cap_h) / 2;
    draw_os_inline_baseline(
        c,
        primary_font,
        x,
        baseline,
        primary_col,
        ver_col,
        &head_fit,
        ver_fit.as_deref(),
        suf_fit.as_deref(),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_os_inline_center(
    c: &mut Canvas,
    primary_font: &FontStrike,
    x0: i32,
    w: i32,
    y0: i32,
    h: i32,
    primary_col: u32,
    ver_col: u32,
    head: &str,
    version: Option<&str>,
    suffix: Option<&str>,
) {
    let (head_fit, ver_fit, suf_fit) =
        fit_os_inline_parts(primary_font, head, version, suffix, (w - 16).max(60));
    let tw = measure_os_inline_parts(
        primary_font,
        &head_fit,
        ver_fit.as_deref(),
        suf_fit.as_deref(),
    );
    let tx = x0 + (w - tw) / 2;
    let cap_h = ((i32::from(primary_font.px) * 73) + 50) / 100;
    let baseline = y0 + (h + cap_h) / 2;
    draw_os_inline_baseline(
        c,
        primary_font,
        tx,
        baseline,
        primary_col,
        ver_col,
        &head_fit,
        ver_fit.as_deref(),
        suf_fit.as_deref(),
    );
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

fn draw_footer_custom(c: &mut Canvas, text: &str) {
    c.fill_rect(0, FOOTER_Y, SCREEN_W as i32, 1, COL_BORDER);
    let fy = FOOTER_Y + 1;
    let fh = SCREEN_H as i32 - fy;
    c.draw_text_center(&INTER_REG_22, 0, SCREEN_W as i32, fy, fh, COL_MUTED, text);
}

fn draw_status_notice_if_any(c: &mut Canvas, notice: Option<&str>) {
    if let Some(msg) = notice {
        let fitted = Canvas::fit_text(&INTER_REG_22, msg, ROW_W - 2 * ROW_TEXT_PAD);
        c.draw_text_center(
            &INTER_REG_22,
            0,
            SCREEN_W as i32,
            FOOTER_Y - 36,
            28,
            COL_AMBER,
            &fitted,
        );
    }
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
    draw_row_os_inline(c, x, y, w, density, kind, focused, starred, label, None);
}

#[allow(clippy::too_many_arguments)]
fn draw_row_os_inline(
    c: &mut Canvas,
    x: i32,
    y: i32,
    w: i32,
    density: RowDensity,
    kind: RowKind,
    focused: bool,
    starred: bool,
    label: &str,
    version: Option<&str>,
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
    let text_max_w = w - 2 * ROW_TEXT_PAD - right_reserve;
    let ver_col = match (kind, effective_focus) {
        (RowKind::Disabled, _) => COL_DISABLED,
        (RowKind::Danger, true) => COL_DANGER_VER_FOCUS,
        (RowKind::Danger, false) => COL_MUTED,
        (_, true) => COL_DISABLED,
        (_, false) => COL_MUTED,
    };
    draw_os_inline_vcenter(
        c,
        font,
        x + ROW_TEXT_PAD,
        y,
        h,
        text_max_w,
        fg,
        ver_col,
        label,
        version,
        None,
    );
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

fn draw_notice_lines(c: &mut Canvas, x: i32, y: i32, max_w: i32, text_col: u32, msg: &str) -> i32 {
    let lines = wrap_lines(&INTER_REG_22, msg, max_w.max(120));
    let line_step = 29;
    let box_h = (lines.len() as i32 * line_step).max(line_step);
    for (idx, ln) in lines.iter().enumerate() {
        c.draw_text_vcenter(
            &INTER_REG_22,
            x,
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
            let (inst_base, inst_ver) = state.installed_name_and_version();
            let h = RowDensity::Regular.height();
            let total_h = if state.allow_uninstall {
                h + 4 + h + 21 + h
            } else {
                h + 4 + h
            };
            let mut y = BODY_Y + (BODY_H - total_h) / 2;
            draw_row_os_inline(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Regular,
                RowKind::Normal,
                focus == 0,
                state.default_os == DefaultOsChoice::Custom,
                &format!("Boot {inst_base}"),
                inst_ver,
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
                    "Restore Factory",
                );
            }
            draw_status_notice_if_any(c, state.status_notice.as_deref());
        }

        Screen::Recovery {
            focus,
            countdown_s,
            paused,
        } => {
            draw_header(c, &state.version);
            draw_footer(c, true, false);
            let (inst_base, inst_ver) = state.installed_name_and_version();
            let mut y = BODY_Y + 22;
            let warn_msg = if paused {
                format!("{inst_base} couldn't start. Countdown paused.")
            } else {
                format!("{inst_base} couldn't start. Booting Mazda Connect in {countdown_s} s.")
            };
            let warn_h = draw_notice_lines(
                c,
                PAD_X + ROW_TEXT_PAD,
                y,
                ROW_W - 2 * ROW_TEXT_PAD,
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
            draw_row_os_inline(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Compact,
                RowKind::Normal,
                focus == 1,
                false,
                &format!("Retry {inst_base}"),
                inst_ver,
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
                    "Restore Factory",
                );
            }
        }

        Screen::MainWithUsb { focus } => {
            draw_header(c, &state.version);
            draw_footer(c, true, fav_footer);
            let (usb_base, usb_ver) = state.usb_name_and_version();
            let (inst_base, inst_ver) = state.installed_name_and_version();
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

            draw_row_os_inline(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Dense,
                RowKind::Normal,
                focus == 0,
                false,
                &format!("Try {usb_base}"),
                usb_ver,
            );
            y += h;
            if state.allow_install {
                y += 3;
                let action_verb = if state.is_same_os_upgrade() {
                    "Upgrade"
                } else {
                    "Install"
                };
                draw_row_os_inline(
                    c,
                    PAD_X,
                    y,
                    ROW_W,
                    RowDensity::Dense,
                    RowKind::Normal,
                    focus == 1,
                    false,
                    &format!("{action_verb} {usb_base}"),
                    usb_ver,
                );
                y += h;
            }

            y += 6;
            c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
            y += 7;

            draw_row_os_inline(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Dense,
                RowKind::Normal,
                focus == usb_rows,
                state.default_os == DefaultOsChoice::Custom,
                &format!("Boot {inst_base}"),
                inst_ver,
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
                    "Restore Factory",
                );
            }
            draw_status_notice_if_any(c, state.status_notice.as_deref());
        }

        Screen::ConfirmUninstall { focus, .. } => {
            draw_header(c, &state.version);
            draw_footer(c, true, false);
            render_confirm_uninstall(c, state, focus);
        }

        Screen::ConfirmInstall { focus, return_to } => {
            draw_header(c, &state.version);
            draw_footer(c, true, false);
            render_confirm_install(c, state, focus, return_to);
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
            let (usb_base, usb_ver) = state.usb_name_and_version();
            if let Some(ver) = usb_ver {
                draw_os_inline_vcenter(
                    c,
                    &INTER_BOLD_24,
                    inner_x + ROW_TEXT_PAD,
                    title_y,
                    title_h,
                    inner_w - 2 * ROW_TEXT_PAD,
                    COL_FG,
                    COL_MUTED,
                    usb_base,
                    Some(ver),
                    Some("on USB"),
                );
            } else {
                let title = format!("{usb_base} on USB");
                let fitted_title =
                    Canvas::fit_text(&INTER_BOLD_24, &title, inner_w - 2 * ROW_TEXT_PAD);
                c.draw_text_vcenter(
                    &INTER_BOLD_24,
                    inner_x + ROW_TEXT_PAD,
                    title_y,
                    title_h,
                    COL_FG,
                    &fitted_title,
                );
            }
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
                let action_label = if state.is_same_os_upgrade() {
                    "Upgrade"
                } else {
                    "Install"
                };
                draw_row(
                    c,
                    inner_x,
                    ry,
                    inner_w,
                    RowDensity::Compact,
                    RowKind::Normal,
                    focus == 2,
                    false,
                    action_label,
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
            let sha_transition = if matches!(kind, ProgressKind::Upgrading) {
                state.upgrade_sha_transition()
            } else {
                None
            };
            let (title_head, title_ver, steps, multi_minute) = match kind {
                ProgressKind::FirstTimeInstall => {
                    let (usb_base, usb_ver) = state.usb_name_and_version();
                    let head = if usb_base.is_empty() {
                        "Installing".to_string()
                    } else {
                        format!("Installing {usb_base}")
                    };
                    (head, usb_ver, &FIRST_INSTALL_STEPS, true)
                }
                ProgressKind::Installing => {
                    let (usb_base, usb_ver) = state.usb_name_and_version();
                    let head = if usb_base.is_empty() {
                        "Installing".to_string()
                    } else {
                        format!("Installing {usb_base}")
                    };
                    (head, usb_ver, &INSTALL_STEPS, false)
                }
                ProgressKind::Upgrading => {
                    let (usb_base, usb_ver) = state.usb_name_and_version();
                    let head = if usb_base.is_empty() {
                        "Upgrading".to_string()
                    } else {
                        format!("Upgrading {usb_base}")
                    };
                    let ver = if sha_transition.is_some() {
                        None
                    } else {
                        usb_ver
                    };
                    (head, ver, &UPGRADE_STEPS, false)
                }
                ProgressKind::Uninstalling => (
                    "Restoring Factory".to_string(),
                    None,
                    &UNINSTALL_STEPS,
                    true,
                ),
            };
            let st = steps[step_idx.min(steps.len() - 1)];
            if matches!(kind, ProgressKind::FirstTimeInstall) && multi_minute && !st.done {
                if let Some(tip) = state
                    .usb
                    .as_ref()
                    .and_then(|u| u.install_tips.first())
                    .map(String::as_str)
                {
                    draw_footer_custom(c, tip);
                } else {
                    draw_footer(c, false, false);
                }
            } else {
                draw_footer(c, false, false);
            }
            let pct = pct_override.unwrap_or(st.pct).min(100);
            let eta = format_eta_secs(eta_secs_override.or(st.eta_secs));
            render_progress_body(
                c,
                &title_head,
                title_ver,
                sha_transition
                    .as_ref()
                    .map(|(a, b)| (a.as_str(), b.as_str())),
                pct,
                st.label,
                eta.as_deref(),
                multi_minute,
                st.done,
            );
        }

        Screen::ActionComplete {
            kind,
            media_removed,
            auto_restart_s,
        } => {
            draw_header(c, &state.version);
            if !kind.requires_media_removal() || media_removed {
                draw_footer_custom(c, "OK  \u{00b7}  Restart");
            }
            render_action_complete(c, kind, media_removed, auto_restart_s);
        }

        Screen::Error {
            kind,
            can_return_to_menu,
        } => {
            draw_header(c, &state.version);
            let footer = match kind {
                ErrorScreenKind::UnsupportedStorage { .. } => "OK  \u{00b7}  Exit",
                _ if can_return_to_menu => "OK  \u{00b7}  Back",
                _ => "OK  \u{00b7}  Restart",
            };
            draw_footer_custom(c, footer);
            render_error_screen(c, kind, can_return_to_menu);
        }
    }
}

fn format_restore_factory_subtitle(state: &MenuState) -> String {
    let (inst_base, inst_ver) = state.installed_name_and_version();
    let trimmed = inst_base.trim();
    if state.is_first_time_install || trimmed.is_empty() || trimmed == DEFAULT_UNNAMED_OS {
        "Restores factory Mazda Connect.".to_string()
    } else if let Some(ver) = inst_ver {
        format!("Removes {trimmed} {ver} and mzd-boot.")
    } else {
        format!("Removes {trimmed} and mzd-boot.")
    }
}

fn render_confirm_uninstall(c: &mut Canvas, state: &MenuState, focus: usize) {
    let sub = format_restore_factory_subtitle(state);
    if !state.require_scratch_for_uninstall {
        render_confirm_legacy_uninstall(c, &sub, focus);
        return;
    }
    let h = RowDensity::Compact.height();
    let (text_col, gate_msg) = match state.scratch_media {
        Some(media) => (COL_MUTED, media.ready_text()),
        None => match state.scratch_issue {
            Some(issue) => (COL_AMBER, issue.guidance_text()),
            None => (COL_AMBER, UNINSTALL_NEED_USB_TEXT),
        },
    };
    let notice_max_w = ROW_W - 2 * ROW_TEXT_PAD;
    let gate_lines = wrap_lines(&INTER_REG_22, gate_msg, notice_max_w);
    let gate_h = (gate_lines.len() as i32 * 29).max(29);
    let total_h = 34 + 6 + 26 + 14 + gate_h + 20 + h + 4 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        34,
        COL_FG,
        "Restore Factory?",
    );
    y += 34 + 6;
    let fitted_sub = Canvas::fit_text(&INTER_REG_22, &sub, notice_max_w);
    c.draw_text_vcenter(
        &INTER_REG_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        26,
        COL_MUTED,
        &fitted_sub,
    );
    y += 26 + 14;

    let drawn_h = draw_notice_lines(c, PAD_X + ROW_TEXT_PAD, y, notice_max_w, text_col, gate_msg);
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
        "Restore Factory",
    );
}

fn render_confirm_legacy_uninstall(c: &mut Canvas, sub: &str, focus: usize) {
    let h = RowDensity::Regular.height();
    let head_h = 34 + 6 + 26 + 24;
    let total_h = head_h + h + 4 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        34,
        COL_FG,
        "Restore Factory?",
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
        RowKind::Danger,
        focus == 1,
        false,
        "Restore Factory",
    );
}

fn render_confirm_install(
    c: &mut Canvas,
    state: &MenuState,
    focus: usize,
    return_to: ReturnScreen,
) {
    let (usb_base, usb_ver) = state.usb_name_and_version();
    let cancel_label = if return_to == ReturnScreen::ExitToCaller {
        "Exit"
    } else {
        "Cancel"
    };
    let density = RowDensity::Regular;
    let row_h = density.height();
    let row_gap = 4;
    let title_h = 34;
    let text_x = PAD_X + ROW_TEXT_PAD;
    let text_max_w = ROW_W - 2 * ROW_TEXT_PAD;
    let list_h = 2 * row_h + row_gap;
    let safe_focus = focus.min(1);

    let draw_title = |c: &mut Canvas, y: i32| {
        if usb_base.is_empty() {
            c.draw_text_vcenter(&INTER_BOLD_28, text_x, y, title_h, COL_FG, "Install");
        } else {
            draw_os_inline_vcenter(
                c,
                &INTER_BOLD_28,
                text_x,
                y,
                title_h,
                text_max_w,
                COL_FG,
                COL_MUTED,
                usb_base,
                usb_ver,
                None,
            );
        }
    };

    if state.is_first_time_install {
        // Minimalist first-time confirm: OS Title (`Greenlight  2.0.0`, fallback `Install`) +
        // `Exit`/`Cancel` (safe default focus 0) / `Install`.
        let title_gap = 24;
        let total_h = title_h + title_gap + list_h;
        let mut y = BODY_Y + (BODY_H - total_h) / 2;

        draw_title(c, y);
        y += title_h + title_gap;

        draw_row(
            c,
            PAD_X,
            y,
            ROW_W,
            density,
            RowKind::Normal,
            safe_focus == 0,
            false,
            cancel_label,
        );
        y += row_h + row_gap;
        draw_row(
            c,
            PAD_X,
            y,
            ROW_W,
            density,
            RowKind::Normal,
            safe_focus == 1,
            false,
            "Install",
        );
        return;
    }

    // Upgrade / OS swap: OS Title (`Greenlight  2.0.0`) + single quiet muted transition line
    // (`fe329cde → aab38211` for same-version dev upgrades, or `Greenlight 0.4.0 → 2.0.0` /
    // `Greenlight 2.0.0 → OtherOS 1.0.0`, appending `  ·  mzd-boot X.Y.Z` inline if bundled
    // differs) + `Exit`/`Cancel` / `Upgrade` (same OS) or `Install` (OS swap).
    let sub_h = 28;
    let title_gap = 8;
    let sub_bottom_gap = 24;
    let total_h = title_h + title_gap + sub_h + sub_bottom_gap + list_h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    draw_title(c, y);
    y += title_h + title_gap;

    let (left_txt, right_core) = if let Some((old8, new8)) = state.upgrade_sha_transition() {
        (old8, new8)
    } else {
        let (inst_base, inst_ver) = state.installed_name_and_version();
        let left = match inst_ver {
            Some(v) => format!("{inst_base} {v}"),
            None => inst_base.to_string(),
        };
        let right = if !inst_base.is_empty() && inst_base.eq_ignore_ascii_case(usb_base) {
            usb_ver
                .map(str::to_string)
                .unwrap_or_else(|| usb_base.to_string())
        } else if let Some(v) = usb_ver {
            format!("{usb_base} {v}")
        } else {
            usb_base.to_string()
        };
        (left, right)
    };
    let right_txt = match state.mzd_boot_transition_labels() {
        Some((_, new_mb)) => format!("{right_core}  \u{00b7}  mzd-boot {new_mb}"),
        None => right_core,
    };

    let cap_h = ((i32::from(INTER_REG_22.px) * 73) + 50) / 100;
    let baseline = y + (sub_h + cap_h) / 2;
    let mut pen_x = text_x;
    let left_fit = Canvas::fit_text(&INTER_REG_22, &left_txt, (text_max_w / 2 - 20).max(80));
    c.draw_text_baseline(&INTER_REG_22, pen_x, baseline, COL_MUTED, &left_fit);
    pen_x += Canvas::measure_text(&INTER_REG_22, &left_fit) + 10;
    pen_x += c.draw_right_arrow(pen_x, baseline, COL_MUTED) + 10;
    let rem_w = (text_x + text_max_w - pen_x).max(80);
    let right_fit = Canvas::fit_text(&INTER_REG_22, &right_txt, rem_w);
    c.draw_text_baseline(&INTER_REG_22, pen_x, baseline, COL_MUTED, &right_fit);
    y += sub_h + sub_bottom_gap;

    let action_label = if state.is_same_os_upgrade() {
        "Upgrade"
    } else {
        "Install"
    };
    draw_row(
        c,
        PAD_X,
        y,
        ROW_W,
        density,
        RowKind::Normal,
        safe_focus == 0,
        false,
        cancel_label,
    );
    y += row_h + row_gap;
    draw_row(
        c,
        PAD_X,
        y,
        ROW_W,
        density,
        RowKind::Normal,
        safe_focus == 1,
        false,
        action_label,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_os_transition_center(
    c: &mut Canvas,
    primary_font: &FontStrike,
    x0: i32,
    w: i32,
    y0: i32,
    h: i32,
    primary_col: u32,
    ver_col: u32,
    head: &str,
    left: &str,
    right: &str,
) {
    let max_w = (w - 2 * PAD_X).max(160);
    let left_fit = Canvas::fit_text(&INTER_REG_22, left, 160);
    let right_fit = Canvas::fit_text(&INTER_REG_22, right, 160);
    let arrow_gap = 8;
    let arrow_w = 16;
    let left_w = Canvas::measure_text(&INTER_REG_22, &left_fit);
    let right_w = Canvas::measure_text(&INTER_REG_22, &right_fit);
    let trans_w = left_w + arrow_gap + arrow_w + arrow_gap + right_w;
    let head_budget = (max_w - INLINE_VER_GAP - trans_w).max(80);
    let head_fit = Canvas::fit_text(primary_font, head, head_budget);
    let head_w = Canvas::measure_text(primary_font, &head_fit);
    let total_w = head_w + INLINE_VER_GAP + trans_w;
    let cap_h = ((i32::from(primary_font.px) * 73) + 50) / 100;
    let baseline = y0 + (h + cap_h) / 2;
    let mut pen_x = x0 + (w - total_w) / 2;
    c.draw_text_baseline(primary_font, pen_x, baseline, primary_col, &head_fit);
    pen_x += head_w + INLINE_VER_GAP;
    c.draw_text_baseline(&INTER_REG_22, pen_x, baseline, ver_col, &left_fit);
    pen_x += left_w + arrow_gap;
    pen_x += c.draw_right_arrow(pen_x, baseline, ver_col) + arrow_gap;
    c.draw_text_baseline(&INTER_REG_22, pen_x, baseline, ver_col, &right_fit);
}

#[allow(clippy::too_many_arguments)]
fn render_progress_body(
    c: &mut Canvas,
    title_head: &str,
    title_ver: Option<&str>,
    title_transition: Option<(&str, &str)>,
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

    if let Some((left, right)) = title_transition {
        draw_os_transition_center(
            c,
            &INTER_BOLD_28,
            0,
            SCREEN_W as i32,
            y,
            title_h,
            COL_FG,
            COL_MUTED,
            title_head,
            left,
            right,
        );
    } else {
        draw_os_inline_center(
            c,
            &INTER_BOLD_28,
            0,
            SCREEN_W as i32,
            y,
            title_h,
            COL_FG,
            COL_MUTED,
            title_head,
            title_ver,
            None,
        );
    }
    y += title_h + gap;

    let (caution, c_col) = if done {
        ("Done.", COL_MUTED)
    } else if multi_minute_p1_copy {
        ("Do not turn off the car or remove USB/SD.", COL_AMBER)
    } else {
        ("Do not turn off the car.", COL_AMBER)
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
            "Press brake or open driver door every 5 mins.",
        );
        y += acc_h;
    }
    y += gap;

    let track_w = 500;
    let pct_gap = 14;
    let pct_col_w = 56;
    let total_bar_w = track_w + pct_gap + pct_col_w;
    let track_x = (SCREEN_W as i32 - total_bar_w) / 2;
    c.fill_rounded_rect(track_x, y, track_w, bar_h, 6, COL_PROG_TRACK);
    if pct > 0 {
        let fill_w = ((track_w * i32::from(pct.min(100))) / 100).max(12);
        c.fill_rounded_rect(track_x, y, fill_w, bar_h, 6, COL_FG);
    }
    let pct_text = format!("{}%", pct.min(100));
    c.draw_text_vcenter(
        &INTER_REG_22,
        track_x + track_w + pct_gap,
        y - 8,
        28,
        if done { COL_FG } else { COL_MUTED },
        &pct_text,
    );
    y += bar_h + gap;

    let status_line = if done {
        step_label.to_string()
    } else if let Some(eta) = eta_label {
        format!("{step_label}  \u{00b7}  {eta}")
    } else {
        step_label.to_string()
    };
    let (s_font, s_col) = if done {
        (&INTER_BOLD_22, COL_FG)
    } else {
        (&INTER_REG_22, COL_MUTED)
    };
    c.draw_text_center(s_font, 0, SCREEN_W as i32, y, step_h, s_col, &status_line);
}

fn render_action_complete(
    c: &mut Canvas,
    kind: CompleteKind,
    media_removed: bool,
    auto_restart_s: Option<u8>,
) {
    let restart_enabled = !kind.requires_media_removal() || media_removed;
    let prompt_col = if kind.requires_media_removal() && !media_removed {
        COL_AMBER
    } else if auto_restart_s.is_some() {
        COL_MUTED
    } else {
        COL_FG
    };

    let h = RowDensity::Regular.height();
    let title_h = 36;
    let sub_h = 28;
    let total_h = title_h + 12 + sub_h + 28 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        title_h,
        COL_FG,
        kind.title(),
    );
    y += title_h + 12;

    let prompt = kind.prompt_text(media_removed, auto_restart_s);
    let fitted = Canvas::fit_text(&INTER_REG_22, &prompt, ROW_W - 2 * ROW_TEXT_PAD);
    c.draw_text_vcenter(
        &INTER_REG_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        sub_h,
        prompt_col,
        &fitted,
    );
    y += sub_h + 28;

    draw_row(
        c,
        PAD_X,
        y,
        ROW_W,
        RowDensity::Regular,
        if restart_enabled {
            RowKind::Normal
        } else {
            RowKind::Disabled
        },
        restart_enabled,
        false,
        "Restart",
    );
}

fn render_error_screen(c: &mut Canvas, kind: ErrorScreenKind, can_return_to_menu: bool) {
    let h = RowDensity::Regular.height();
    let title_h = 36;
    let body_max_w = ROW_W - 2 * ROW_TEXT_PAD;
    let body_lines = wrap_lines(&INTER_REG_22, kind.body(), body_max_w);
    let body_h = (body_lines.len() as i32 * 29).max(29);
    let diag_h = if kind.diagnostic_code().is_some() {
        10 + 28
    } else {
        0
    };
    let total_h = title_h + 14 + body_h + diag_h + 28 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        title_h,
        COL_AMBER,
        kind.title(),
    );
    y += title_h + 14;

    let drawn_h = draw_notice_lines(c, PAD_X + ROW_TEXT_PAD, y, body_max_w, COL_FG, kind.body());
    y += drawn_h;

    if let Some(code) = kind.diagnostic_code() {
        y += 10;
        let label = format!("Code: {code}");
        c.draw_text_vcenter(
            &INTER_REG_22,
            PAD_X + ROW_TEXT_PAD,
            y,
            28,
            COL_MUTED,
            &label,
        );
        y += 28;
    }
    y += 28;

    draw_row(
        c,
        PAD_X,
        y,
        ROW_W,
        RowDensity::Regular,
        RowKind::Normal,
        true,
        false,
        kind.button_label(can_return_to_menu),
    );
}

/// Standalone progress frame specification shared by Linux DRM `mzd-boot` and Stock `3.0.35`
/// `/dev/fb0` Stage 2 / PID-1 flash-helper (zero duplicated font or renderer code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneProgressFrame<'a> {
    pub kind: ProgressKind,
    pub os_name: &'a str,
    /// Optional `(from, to)` transition shown inline with a vector right arrow (`draw_right_arrow`)
    /// beside the progress heading (e.g. `("fe329cde", "aab38211")` on non-release upgrades).
    pub transition: Option<(&'a str, &'a str)>,
    pub pct: u8,
    pub step_label: &'a str,
    pub eta_label: Option<&'a str>,
    pub multi_minute_p1_copy: bool,
    pub done: bool,
    pub tip: Option<&'a str>,
    pub version: &'a str,
}

/// Render a standalone 800×480 `XRGB8888` progress screen via the single canonical `Canvas` +
/// `font_inter` renderer.
pub fn render_standalone_progress(spec: &StandaloneProgressFrame<'_>) -> Canvas {
    let mut c = Canvas::new();
    draw_header(&mut c, spec.version);
    if matches!(
        spec.kind,
        ProgressKind::FirstTimeInstall | ProgressKind::Installing
    ) && spec.multi_minute_p1_copy
        && !spec.done
    {
        if let Some(tip) = spec.tip {
            draw_footer_custom(&mut c, tip);
        }
    }
    let (title_head, title_ver, title_transition) = match spec.kind {
        ProgressKind::FirstTimeInstall | ProgressKind::Installing => {
            let (base, ver) = split_os_name_version(spec.os_name);
            let head = if base.is_empty() {
                "Installing".to_string()
            } else {
                format!("Installing {base}")
            };
            (head, ver, None)
        }
        ProgressKind::Upgrading => {
            let (base, ver) = split_os_name_version(spec.os_name);
            let head = if base.is_empty() {
                "Upgrading".to_string()
            } else {
                format!("Upgrading {base}")
            };
            let eff_ver = if spec.transition.is_some() { None } else { ver };
            (head, eff_ver, spec.transition)
        }
        ProgressKind::Uninstalling => ("Restoring Factory".to_string(), None, None),
    };
    render_progress_body(
        &mut c,
        &title_head,
        title_ver,
        title_transition,
        spec.pct,
        spec.step_label,
        spec.eta_label,
        spec.multi_minute_p1_copy,
        spec.done,
    );
    c
}

/// Render a calm 800×480 `XRGB8888` transition status screen (e.g. `"Returning to Mazda Connect..."`,
/// `"Starting Greenlight..."`) immediately on OS-boot exit actions so the screen
/// never appears frozen while unmounting, blanking LVDS, or triggering reset/kexec.
pub fn render_standalone_status(title: &str, subtitle: Option<&str>, version: &str) -> Canvas {
    let mut c = Canvas::new();
    draw_header(&mut c, version);
    let title_h = 36;
    let sub_h = 28;
    let total_h = if subtitle.is_some() {
        title_h + 10 + sub_h
    } else {
        title_h
    };
    let mut y = BODY_Y + (BODY_H - total_h) / 2;
    let fitted_title = Canvas::fit_text(&INTER_BOLD_28, title, ROW_W);
    c.draw_text_center(
        &INTER_BOLD_28,
        0,
        SCREEN_W as i32,
        y,
        title_h,
        COL_FG,
        &fitted_title,
    );
    if let Some(sub) = subtitle {
        y += title_h + 10;
        let fitted_sub = Canvas::fit_text(&INTER_REG_22, sub, ROW_W);
        c.draw_text_center(
            &INTER_REG_22,
            0,
            SCREEN_W as i32,
            y,
            sub_h,
            COL_MUTED,
            &fitted_sub,
        );
    }
    c
}

/// Render a standalone 800×480 `XRGB8888` Install/Update/Restore Complete screen (blank footer
/// while Restore waits for USB/SD removal; `OK  ·  Restart` once ready or on Install/Update).
pub fn render_standalone_complete(
    kind: CompleteKind,
    media_removed: bool,
    auto_restart_s: Option<u8>,
    version: &str,
) -> Canvas {
    let mut c = Canvas::new();
    draw_header(&mut c, version);
    if !kind.requires_media_removal() || media_removed {
        draw_footer_custom(&mut c, "OK  \u{00b7}  Restart");
    }
    render_action_complete(&mut c, kind, media_removed, auto_restart_s);
    c
}

/// Standalone calm error screen copy shared by Stock `3.0.35` `/dev/fb0` Stage 2 / PID-1 helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandaloneErrorFrame<'a> {
    pub title: &'a str,
    pub reassurance: &'a str,
    pub detail: &'a str,
    pub button_label: &'a str,
    pub version: &'a str,
}

/// Render a standalone 800×480 `XRGB8888` calm error screen with reassurance + recovery guidance.
pub fn render_standalone_error(spec: &StandaloneErrorFrame<'_>) -> Canvas {
    let mut c = Canvas::new();
    draw_header(&mut c, spec.version);
    let footer = format!("OK  {}", spec.button_label);
    draw_footer_custom(&mut c, &footer);

    let h = RowDensity::Regular.height();
    let title_h = 34;
    let reass_h = 29;
    let body_max_w = ROW_W - 2 * ROW_TEXT_PAD;
    let detail_lines = wrap_lines(&INTER_REG_22, spec.detail, body_max_w);
    let detail_h = (detail_lines.len() as i32 * 29).max(29);
    let total_h = title_h + 12 + reass_h + 10 + detail_h + 26 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        title_h,
        COL_FG,
        spec.title,
    );
    y += title_h + 12;
    c.draw_text_vcenter(
        &INTER_REG_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        reass_h,
        COL_AMBER,
        spec.reassurance,
    );
    y += reass_h + 10;
    let drawn_h = draw_notice_lines(
        &mut c,
        PAD_X + ROW_TEXT_PAD,
        y,
        body_max_w,
        COL_MUTED,
        spec.detail,
    );
    y += drawn_h + 26;
    draw_row(
        &mut c,
        PAD_X,
        y,
        ROW_W,
        RowDensity::Regular,
        RowKind::Normal,
        true,
        false,
        spec.button_label,
    );
    c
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
            id: Some("myos".to_string()),
            name: "MyOS".to_string(),
            version: Some("1.0".to_string()),
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "22".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: None,
            bundled_mzd_boot_version: None,
            install_tips: Vec::new(),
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
                installed_id: Some("greenlight".to_string()),
                installed_name: "Greenlight".to_string(),
                installed_version: Some("0.4.0".to_string()),
                installed_rootfs_sha256: None,
                installed_mzd_boot_sha256: None,
                is_first_time_install: false,
                cancel_exits_to_stock: false,
                default_os: def_os,
                require_scratch_for_uninstall: true,
                scratch_media: scratch,
                scratch_issue: None,
                status_notice: None,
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
            installed_id: Some("greenlight".to_string()),
            installed_name: "Greenlight".to_string(),
            installed_version: Some("0.4.0".to_string()),
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: true,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            allow_install: true,
            allow_uninstall: true,
            usb: None,
            screen: Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::Main,
            },
        };
        render_menu(&st_locked, &mut c);
        assert!(c.pixels.contains(&COL_AMBER));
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
        assert!(c.pixels.contains(&COL_WHITE));
        assert!(!c.pixels.contains(&COL_AMBER));

        // Legacy non-p3 Split-TOOB confirm renders red focus bar without amber scratch notice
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
        assert!(!c.pixels.contains(&COL_AMBER));
    }

    #[test]
    fn unified_confirm_install_variants_and_inline_versions_render_distinctly() {
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);

        let mut usb_same = UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            id: Some("greenlight".to_string()),
            name: "Greenlight".to_string(),
            version: Some("0.5.0".to_string()),
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "22".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: Some(sha_a.clone()),
            bundled_mzd_boot_version: Some("0.4.0".to_string()),
            install_tips: Vec::new(),
        };

        let st_same = MenuState {
            version: "v0.4.0".to_string(),
            installed_id: Some("greenlight".to_string()),
            installed_name: "Greenlight".to_string(),
            installed_version: Some("0.4.0".to_string()),
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: Some(sha_a.clone()),
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: true,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            allow_install: true,
            allow_uninstall: true,
            usb: Some(usb_same.clone()),
            screen: Screen::ConfirmInstall {
                focus: 0,
                return_to: ReturnScreen::MainWithUsb,
            },
        };

        usb_same.id = Some("myos".to_string());
        usb_same.name = "MyOS".to_string();
        usb_same.version = Some("1.0".to_string());
        usb_same.bundled_mzd_boot_sha256 = Some(sha_b);
        usb_same.bundled_mzd_boot_version = Some("0.5.0".to_string());
        let st_diff = MenuState {
            usb: Some(usb_same.clone()),
            ..st_same.clone()
        };

        let st_first = MenuState {
            is_first_time_install: true,
            usb: Some(usb_same),
            ..st_same.clone()
        };

        let mut c_same = Canvas::new();
        let mut c_diff = Canvas::new();
        let mut c_first = Canvas::new();
        render_menu(&st_same, &mut c_same);
        render_menu(&st_diff, &mut c_diff);
        render_menu(&st_first, &mut c_first);

        assert_ne!(c_same.pixels, c_diff.pixels);
        assert_ne!(c_same.pixels, c_first.pixels);
        assert_ne!(c_diff.pixels, c_first.pixels);

        // Vector right-arrow renders visible pixels cleanly on a blank canvas
        let mut c_arr = Canvas::new();
        let w = c_arr.draw_right_arrow(100, 120, COL_MUTED);
        assert_eq!(w, 16);
        assert!(c_arr.pixels.iter().filter(|&&p| p != COL_BG).count() > 30);

        // Main menu focused row renders inline muted version in COL_DISABLED (#52525B) on white bar
        let mut c_main = Canvas::new();
        let st_main = MenuState {
            screen: Screen::Main { focus: 0 },
            ..st_same
        };
        render_menu(&st_main, &mut c_main);
        assert!(c_main.pixels.contains(&COL_FG));
        assert!(c_main.pixels.contains(&COL_DISABLED));
    }

    #[test]
    fn polish_single_line_backup_notices_recovery_retry_and_question_titles() {
        let callout_w = ROW_W - 2 * ROW_TEXT_PAD - 19; // 673 px inside 800x480
        for msg in [
            UNINSTALL_NEED_USB_TEXT,
            ScratchMedia::UsbDrive.ready_text(),
            ScratchMedia::SdCard.ready_text(),
        ] {
            let lines = wrap_lines(&INTER_REG_22, msg, callout_w);
            assert_eq!(
                lines.len(),
                1,
                "uninstall notice must fit cleanly on 1 line at 22 px Inter: {msg:?} -> {lines:?}"
            );
            assert!(
                Canvas::measure_text(&INTER_REG_22, msg) <= callout_w,
                "message exceeds callout width ({callout_w} px): {msg:?}"
            );
        }

        // Recovery `Retry Greenlight 0.4.0` renders inline muted version (differs from version-free)
        let mut st_rec_ver = MenuState::new_recovery("v0.4.0", Some("Greenlight"), 12, true, true);
        st_rec_ver.installed_version = Some("0.4.0".to_string());
        st_rec_ver.screen = Screen::Recovery {
            focus: 1,
            countdown_s: 12,
            paused: true,
        };
        let mut st_rec_nover = st_rec_ver.clone();
        st_rec_nover.installed_version = None;
        let mut c_rec_ver = Canvas::new();
        let mut c_rec_nover = Canvas::new();
        render_menu(&st_rec_ver, &mut c_rec_ver);
        render_menu(&st_rec_nover, &mut c_rec_nover);
        assert_ne!(c_rec_ver.pixels, c_rec_nover.pixels);
        assert!(c_rec_ver.pixels.contains(&COL_DISABLED));

        // ConfirmInstall renders distinct `Exit` (ExitToCaller) vs `Cancel` (MainWithUsb) labels
        let mut st_ci_exit = MenuState::new_main(
            "v0.4.0",
            Some("Greenlight"),
            Some(UsbBundleInfo {
                bundle_dir: PathBuf::from("/mnt/usb"),
                id: Some("greenlight".to_string()),
                name: "Greenlight".to_string(),
                version: Some("2.0.0".to_string()),
                kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
                kernel_sha256: "00".repeat(32),
                dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
                dtb_sha256: "22".repeat(32),
                initramfs_path: None,
                initramfs_sha256: None,
                two_stage: None,
                rootfs_tar_sha256: None,
                cmdline: None,
                bundled_mzd_boot_sha256: None,
                bundled_mzd_boot_version: None,
                install_tips: Vec::new(),
            }),
            true,
            true,
        );
        st_ci_exit.is_first_time_install = true;
        st_ci_exit.screen = Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::ExitToCaller,
        };
        let mut st_ci_cancel = st_ci_exit.clone();
        st_ci_cancel.screen = Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::MainWithUsb,
        };
        let mut c_ci_exit = Canvas::new();
        let mut c_ci_cancel = Canvas::new();
        render_menu(&st_ci_exit, &mut c_ci_exit);
        render_menu(&st_ci_cancel, &mut c_ci_cancel);
        assert_ne!(c_ci_exit.pixels, c_ci_cancel.pixels);

        // Restore Factory subtitle covers versioned, unversioned, and empty-slot installs
        let mut st_u_ver = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        st_u_ver.installed_version = Some("0.4.0".to_string());
        st_u_ver.screen = Screen::ConfirmUninstall {
            focus: 0,
            return_to: ReturnScreen::Main,
        };
        assert_eq!(
            format_restore_factory_subtitle(&st_u_ver),
            "Removes Greenlight 0.4.0 and mzd-boot."
        );
        let mut st_u_nover = st_u_ver.clone();
        st_u_nover.installed_version = None;
        assert_eq!(
            format_restore_factory_subtitle(&st_u_nover),
            "Removes Greenlight and mzd-boot."
        );
        let mut st_u_empty = st_u_nover.clone();
        st_u_empty.is_first_time_install = true;
        assert_eq!(
            format_restore_factory_subtitle(&st_u_empty),
            "Restores factory Mazda Connect."
        );
        let mut c_u_ver = Canvas::new();
        let mut c_u_nover = Canvas::new();
        render_menu(&st_u_ver, &mut c_u_ver);
        render_menu(&st_u_nover, &mut c_u_nover);
        assert_ne!(c_u_ver.pixels, c_u_nover.pixels);

        // First-time Install Confirm `Install Greenlight 0.5.0?` vs versionless `Install <unnamed>?`
        let usb_ver = UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            id: Some("greenlight".to_string()),
            name: "Greenlight".to_string(),
            version: Some("0.5.0".to_string()),
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "22".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: None,
            bundled_mzd_boot_version: None,
            install_tips: Vec::new(),
        };
        let mut st_f_ver = MenuState::new_main("v0.4.0", None, Some(usb_ver.clone()), true, true);
        st_f_ver.is_first_time_install = true;
        st_f_ver.screen = Screen::ConfirmInstall {
            focus: 0,
            return_to: ReturnScreen::MainWithUsb,
        };
        let mut usb_unnamed = usb_ver;
        usb_unnamed.name = "<unnamed>".to_string();
        usb_unnamed.version = None;
        let mut st_f_unnamed = st_f_ver.clone();
        st_f_unnamed.usb = Some(usb_unnamed);
        let mut c_f_ver = Canvas::new();
        let mut c_f_unnamed = Canvas::new();
        render_menu(&st_f_ver, &mut c_f_ver);
        render_menu(&st_f_unnamed, &mut c_f_unnamed);
        assert_ne!(c_f_ver.pixels, c_f_unnamed.pixels);
    }

    #[test]
    fn pr2_complete_error_scratch_issues_atlas_glyphs_and_single_line_fit() {
        use crate::state::{CompleteKind, ErrorScreenKind, ScratchIssue};

        let notice_max_w = ROW_W - 2 * ROW_TEXT_PAD; // 692 px inside 800x480
        let prompt_install_3s = CompleteKind::Install.prompt_text(false, Some(3));
        let prompt_install_ok = CompleteKind::Install.prompt_text(false, None);
        let prompt_update_1s = CompleteKind::Update.prompt_text(false, Some(1));
        let prompt_restore_plugged = CompleteKind::Restore.prompt_text(false, None);
        let prompt_restore_removed = CompleteKind::Restore.prompt_text(true, None);
        let single_line_notices = [
            UNINSTALL_NEED_USB_TEXT,
            ScratchMedia::UsbDrive.ready_text(),
            ScratchMedia::SdCard.ready_text(),
            ScratchIssue::ExfatSd.guidance_text(),
            ScratchIssue::NtfsSd.guidance_text(),
            ScratchIssue::UnformattedSd.guidance_text(),
            ScratchIssue::InsufficientSpaceSd.guidance_text(),
            ScratchIssue::ReadOnlySd.guidance_text(),
            prompt_install_3s.as_str(),
            prompt_install_ok.as_str(),
            prompt_update_1s.as_str(),
            prompt_restore_plugged.as_str(),
            prompt_restore_removed.as_str(),
            "Could not save default.",
        ];
        for msg in single_line_notices {
            // Every glyph MUST exist in Inter atlas (0x20..=0x7e or 0x00b7 — never fallback `?`!)
            for ch in msg.chars() {
                let cp = ch as u32;
                assert!(
                    (0x20..=0x7e).contains(&cp) || cp == 0x00b7,
                    "unsupported Inter atlas glyph U+{cp:04X} ({ch:?}) in {msg:?}"
                );
            }
            let lines = wrap_lines(&INTER_REG_22, msg, notice_max_w);
            assert_eq!(
                lines.len(),
                1,
                "notice must fit cleanly on 1 line ({notice_max_w} px): {msg:?} -> {lines:?}"
            );
        }

        // Verify ErrorScreenKind copy uses only supported Inter atlas glyphs and zero raw "OS"
        for kind in [
            ErrorScreenKind::InstallFailedPreWrite,
            ErrorScreenKind::UpdateFailedPreWrite,
            ErrorScreenKind::RestoreFailedPreWrite,
            ErrorScreenKind::RecoverySafeToResume,
            ErrorScreenKind::LowBatteryPreWrite,
            ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" },
        ] {
            for txt in [kind.title(), kind.body()] {
                for ch in txt.chars() {
                    let cp = ch as u32;
                    assert!(
                        (0x20..=0x7e).contains(&cp) || cp == 0x00b7,
                        "unsupported glyph U+{cp:04X} in error text {txt:?}"
                    );
                }
                assert!(!txt.contains(" OS"), "avoid jargon 'OS' in {txt:?}");
            }
        }

        // Render ActionComplete: Restore (USB/SD present = amber prompt + disabled Restart vs
        // removed = white prompt + focused Restart) AND Install/Update (calm auto-restart without
        // amber even while USB remains plugged in)!
        let mut c_restore_plugged = Canvas::new();
        let mut c_restore_removed = Canvas::new();
        let mut c_install_auto = Canvas::new();
        let mut c_update_auto = Canvas::new();
        render_menu(
            &MenuState::new_complete("v0.4.0", CompleteKind::Restore, false),
            &mut c_restore_plugged,
        );
        render_menu(
            &MenuState::new_complete("v0.4.0", CompleteKind::Restore, true),
            &mut c_restore_removed,
        );
        render_menu(
            &MenuState::new_complete("v0.4.0", CompleteKind::Install, false),
            &mut c_install_auto,
        );
        render_menu(
            &MenuState::new_complete("v0.4.0", CompleteKind::Update, false),
            &mut c_update_auto,
        );
        assert_ne!(c_restore_plugged.pixels, c_restore_removed.pixels);
        assert_ne!(c_install_auto.pixels, c_update_auto.pixels);
        assert!(
            c_restore_plugged.pixels.contains(&COL_AMBER),
            "ActionComplete(Restore) while USB/SD still plugged MUST highlight prompt in COL_AMBER"
        );
        assert!(
            !c_restore_removed.pixels.contains(&COL_AMBER),
            "ActionComplete(Restore) after removal MUST snap prompt to calm white (no amber)"
        );
        assert!(
            !c_install_auto.pixels.contains(&COL_AMBER),
            "ActionComplete(Install) auto-restart MUST NOT show amber unplug warning"
        );
        assert!(
            !c_update_auto.pixels.contains(&COL_AMBER),
            "ActionComplete(Update) auto-restart MUST NOT show amber unplug warning"
        );
        assert!(c_restore_plugged.pixels.contains(&COL_FG));

        let mut ce1 = Canvas::new();
        let mut ce2 = Canvas::new();
        render_menu(
            &MenuState::new_error("v0.4.0", ErrorScreenKind::InstallFailedPreWrite, true),
            &mut ce1,
        );
        render_menu(
            &MenuState::new_error("v0.4.0", ErrorScreenKind::RecoverySafeToResume, false),
            &mut ce2,
        );
        assert!(ce1.pixels.contains(&COL_AMBER));
        assert_ne!(ce1.pixels, ce2.pixels);

        // Progress 0% leaves track cleanly empty vs 50% fill
        let mut cp0 = Canvas::new();
        let mut cp50 = Canvas::new();
        let mut sp = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        sp.screen = Screen::Progress {
            kind: ProgressKind::Uninstalling,
            step_idx: 0,
            pct_override: Some(0),
            eta_secs_override: None,
        };
        render_menu(&sp, &mut cp0);
        sp.screen = Screen::Progress {
            kind: ProgressKind::Uninstalling,
            step_idx: 1,
            pct_override: Some(50),
            eta_secs_override: Some(90),
        };
        render_menu(&sp, &mut cp50);
        assert_ne!(cp0.pixels, cp50.pixels);
    }

    #[test]
    fn standalone_fb0_helpers_render_distinct_progress_complete_and_error_frames() {
        let sample_tips: Vec<String> = vec![
            "Dual-boot anytime: hold Back at boot, or switch in Settings.".to_string(),
            "Restore to stock removes everything like it was never there.".to_string(),
            "Touchscreen unlocked, right alongside the Commander knob.".to_string(),
            "Wireless CarPlay on stock hardware. No dongles or hub swap.".to_string(),
        ];
        let p0 = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Installing,
            os_name: "Greenlight 2.0.0",
            transition: None,
            pct: 0,
            step_label: "Preparing",
            eta_label: None,
            multi_minute_p1_copy: true,
            done: false,
            tip: Some(sample_tips[0].as_str()),
            version: "v0.4.0",
        });
        let p50 = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Installing,
            os_name: "Greenlight 2.0.0",
            transition: None,
            pct: 50,
            step_label: "Backing up Mazda resources",
            eta_label: Some("About 3 min remaining"),
            multi_minute_p1_copy: true,
            done: false,
            tip: Some(sample_tips[1].as_str()),
            version: "v0.4.0",
        });
        let p_fast = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Uninstalling,
            os_name: "Greenlight",
            transition: None,
            pct: 64,
            step_label: "Restoring",
            eta_label: None,
            multi_minute_p1_copy: false,
            done: false,
            tip: None,
            version: "v0.4.0",
        });
        assert_eq!(p0.pixels.len(), SCREEN_PIXELS);
        assert!(p0.pixels.contains(&COL_FG));
        assert!(p0.pixels.contains(&COL_AMBER));
        assert_ne!(p0.pixels, p50.pixels);
        assert_ne!(p50.pixels, p_fast.pixels);

        // OS-sourced install tips rotate every 15 s, fit cleanly in 736 px Inter 22 px, return
        // None when the OS bundle supplies no tips, and are strictly OMITTED on Uninstalling!
        for tip in &sample_tips {
            for ch in tip.chars() {
                let cp = ch as u32;
                assert!(
                    (0x20..=0x7e).contains(&cp),
                    "non-ASCII glyph U+{cp:04X} ({ch:?}) in install tip {tip:?}"
                );
            }
            let w = Canvas::measure_text(&INTER_REG_22, tip);
            assert!(
                w <= ROW_W,
                "install tip exceeds {ROW_W} px ({w} px): {tip:?}"
            );
        }
        assert_eq!(select_install_progress_tip(&[], 0), None);
        assert_eq!(
            select_install_progress_tip(&sample_tips, 0),
            Some((0, sample_tips[0].as_str()))
        );
        assert_eq!(
            select_install_progress_tip(&sample_tips, 14),
            Some((0, sample_tips[0].as_str()))
        );
        assert_eq!(
            select_install_progress_tip(&sample_tips, 15),
            Some((1, sample_tips[1].as_str()))
        );
        assert_eq!(
            select_install_progress_tip(&sample_tips, 45),
            Some((3, sample_tips[3].as_str()))
        );
        assert_eq!(
            select_install_progress_tip(&sample_tips, 60),
            Some((0, sample_tips[0].as_str()))
        );

        let p_inst_notip = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Installing,
            os_name: "Greenlight 2.0.0",
            transition: None,
            pct: 25,
            step_label: "Backing up Mazda resources",
            eta_label: None,
            multi_minute_p1_copy: true,
            done: false,
            tip: None,
            version: "v0.4.0",
        });
        let p_inst_tip = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Installing,
            os_name: "Greenlight 2.0.0",
            transition: None,
            pct: 25,
            step_label: "Backing up Mazda resources",
            eta_label: None,
            multi_minute_p1_copy: true,
            done: false,
            tip: Some(sample_tips[2].as_str()),
            version: "v0.4.0",
        });
        assert_ne!(p_inst_notip.pixels, p_inst_tip.pixels);

        let p_uninst_notip = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Uninstalling,
            os_name: "Greenlight",
            transition: None,
            pct: 25,
            step_label: "Restoring Mazda resources",
            eta_label: None,
            multi_minute_p1_copy: true,
            done: false,
            tip: None,
            version: "v0.4.0",
        });
        let p_uninst_suppressed = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Uninstalling,
            os_name: "Greenlight",
            transition: None,
            pct: 25,
            step_label: "Restoring Mazda resources",
            eta_label: None,
            multi_minute_p1_copy: true,
            done: false,
            tip: Some(sample_tips[0].as_str()),
            version: "v0.4.0",
        });
        assert_eq!(
            p_uninst_notip.pixels, p_uninst_suppressed.pixels,
            "tips MUST be suppressed during Restore Factory"
        );

        let status = render_standalone_status("Starting Greenlight...", None, "v0.4.0");
        assert_eq!(status.pixels.len(), SCREEN_PIXELS);
        assert!(status.pixels.contains(&COL_FG));

        let c_inst = render_standalone_complete(CompleteKind::Install, false, Some(3), "v0.4.0");
        let c_upd = render_standalone_complete(CompleteKind::Update, false, Some(2), "v0.4.0");
        let c_rest = render_standalone_complete(CompleteKind::Restore, false, None, "v0.4.0");
        let c_rem = render_standalone_complete(CompleteKind::Restore, true, None, "v0.4.0");
        assert!(!c_inst.pixels.contains(&COL_AMBER));
        assert!(!c_upd.pixels.contains(&COL_AMBER));
        assert!(c_rest.pixels.contains(&COL_AMBER));
        assert!(!c_rem.pixels.contains(&COL_AMBER));
        assert_ne!(c_inst.pixels, c_upd.pixels);
        assert_ne!(c_inst.pixels, c_rest.pixels);
        assert_ne!(c_rest.pixels, c_rem.pixels);

        let err = render_standalone_error(&StandaloneErrorFrame {
            title: "Install Interrupted",
            reassurance: "Your backup is safe on the USB drive.",
            detail: "Leave the USB drive plugged in and restart to resume automatically.",
            button_label: "Restart",
            version: "v0.4.0",
        });
        assert_eq!(err.pixels.len(), SCREEN_PIXELS);
        assert!(err.pixels.contains(&COL_AMBER));
        assert!(err.pixels.contains(&COL_FG));
    }

    #[test]
    fn upgrade_vs_install_wording_and_non_release_sha_transition_render_cleanly() {
        let sha_old = format!("fe329cde{}", "0".repeat(56));
        let sha_new = format!("aab38211{}", "1".repeat(56));
        let mb_a = "a".repeat(64);
        let mb_b = "b".repeat(64);

        let make_usb = |id: &str, name: &str, ver: &str, rf_sha: Option<&str>| UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            id: Some(id.to_string()),
            name: name.to_string(),
            version: Some(ver.to_string()),
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "22".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            two_stage: None,
            rootfs_tar_sha256: rf_sha.map(ToString::to_string),
            cmdline: None,
            bundled_mzd_boot_sha256: Some(mb_a.clone()),
            bundled_mzd_boot_version: Some("2.0.0".to_string()),
            install_tips: Vec::new(),
        };

        // Verify all new UI strings strictly use supported Inter atlas glyphs (zero '?' fallback!)
        for txt in [
            "Upgrade",
            "Upgrading",
            "Upgrade Greenlight",
            "Upgrading Greenlight",
            "Install",
            "Installing",
            "Installing OtherOS",
            "fe329cde",
            "aab38211",
            "aab38211  \u{00b7}  mzd-boot 2.1.0",
        ] {
            for ch in txt.chars() {
                let cp = ch as u32;
                assert!(
                    (0x20..=0x7e).contains(&cp) || cp == 0x00b7,
                    "unsupported Inter atlas glyph U+{cp:04X} ({ch:?}) in {txt:?}"
                );
            }
        }

        // Scenario 1: First-time install (Greenlight 2.0.0)
        let mut st_first = MenuState::new_main(
            "v2.0.0",
            None,
            Some(make_usb(
                "greenlight",
                "Greenlight",
                "2.0.0",
                Some(&sha_new),
            )),
            true,
            false,
        );
        st_first.is_first_time_install = true;
        st_first.screen = Screen::ConfirmInstall {
            focus: 1,
            return_to: ReturnScreen::ExitToCaller,
        };

        // Scenario 2: OS swap (Greenlight 2.0.0 -> OtherOS 1.0.0)
        let mut st_swap = MenuState::new_main(
            "v2.0.0",
            Some("Greenlight"),
            Some(make_usb("otheros", "OtherOS", "1.0.0", Some(&sha_new))),
            true,
            true,
        );
        st_swap.installed_id = Some("greenlight".to_string());
        st_swap.installed_version = Some("2.0.0".to_string());
        st_swap.installed_rootfs_sha256 = Some(sha_old.clone());
        st_swap.installed_mzd_boot_sha256 = Some(mb_a.clone());
        st_swap.screen = Screen::ConfirmInstall {
            focus: 1,
            return_to: ReturnScreen::MainWithUsb,
        };

        // Scenario 3: Release upgrade (Greenlight 2.0.0 -> Greenlight 2.1.0)
        let mut st_rel = MenuState::new_main(
            "v2.0.0",
            Some("Greenlight"),
            Some(make_usb(
                "greenlight",
                "Greenlight",
                "2.1.0",
                Some(&sha_new),
            )),
            true,
            true,
        );
        st_rel.installed_id = Some("greenlight".to_string());
        st_rel.installed_version = Some("2.0.0".to_string());
        st_rel.installed_rootfs_sha256 = Some(sha_old.clone());
        st_rel.installed_mzd_boot_sha256 = Some(mb_a.clone());
        st_rel.screen = Screen::ConfirmInstall {
            focus: 1,
            return_to: ReturnScreen::MainWithUsb,
        };

        // Scenario 4: Non-release dev upgrade (Greenlight 2.0.0 -> 2.0.0, fe329cde -> aab38211)
        let mut st_dev = MenuState::new_main(
            "v2.0.0",
            Some("Greenlight"),
            Some(make_usb(
                "greenlight",
                "Greenlight",
                "2.0.0",
                Some(&sha_new),
            )),
            true,
            true,
        );
        st_dev.installed_id = Some("greenlight".to_string());
        st_dev.installed_version = Some("2.0.0".to_string());
        st_dev.installed_rootfs_sha256 = Some(sha_old.clone());
        st_dev.installed_mzd_boot_sha256 = Some(mb_a);
        st_dev.screen = Screen::ConfirmInstall {
            focus: 1,
            return_to: ReturnScreen::MainWithUsb,
        };

        // Scenario 4b: Dev upgrade with same-SHA fallback (renders 2.0.0 -> 2.0.0, NOT SHA)
        let mut st_dev_nosha = st_dev.clone();
        st_dev_nosha.installed_rootfs_sha256 = None;

        // Scenario 4c: Dev upgrade with different bundled mzd-boot appends `· mzd-boot 2.1.0`
        let mut st_dev_mb = st_dev.clone();
        st_dev_mb.usb.as_mut().unwrap().bundled_mzd_boot_sha256 = Some(mb_b);
        st_dev_mb.usb.as_mut().unwrap().bundled_mzd_boot_version = Some("2.1.0".to_string());

        let mut c_first = Canvas::new();
        let mut c_swap = Canvas::new();
        let mut c_rel = Canvas::new();
        let mut c_dev = Canvas::new();
        let mut c_dev_nosha = Canvas::new();
        let mut c_dev_mb = Canvas::new();
        render_menu(&st_first, &mut c_first);
        render_menu(&st_swap, &mut c_swap);
        render_menu(&st_rel, &mut c_rel);
        render_menu(&st_dev, &mut c_dev);
        render_menu(&st_dev_nosha, &mut c_dev_nosha);
        render_menu(&st_dev_mb, &mut c_dev_mb);

        assert_ne!(c_first.pixels, c_swap.pixels);
        assert_ne!(c_swap.pixels, c_rel.pixels);
        assert_ne!(c_rel.pixels, c_dev.pixels);
        assert_ne!(c_dev.pixels, c_dev_nosha.pixels);
        assert_ne!(c_dev.pixels, c_dev_mb.pixels);

        // MainWithUsb & ParkedPopup show distinct "Upgrade" vs "Install" rows
        let mut st_usb_upg = st_rel.clone();
        st_usb_upg.screen = Screen::MainWithUsb { focus: 1 };
        let mut st_usb_inst = st_rel.clone();
        st_usb_inst.usb.as_mut().unwrap().id = Some("otheros".to_string());
        st_usb_inst.screen = Screen::MainWithUsb { focus: 1 };
        let mut c_u1 = Canvas::new();
        let mut c_u2 = Canvas::new();
        render_menu(&st_usb_upg, &mut c_u1);
        render_menu(&st_usb_inst, &mut c_u2);
        assert_ne!(c_u1.pixels, c_u2.pixels);

        let mut st_pop_upg = st_rel.clone();
        st_pop_upg.screen = Screen::ParkedPopup { focus: 2 };
        let mut st_pop_inst = st_usb_inst.clone();
        st_pop_inst.screen = Screen::ParkedPopup { focus: 2 };
        let mut c_p1 = Canvas::new();
        let mut c_p2 = Canvas::new();
        render_menu(&st_pop_upg, &mut c_p1);
        render_menu(&st_pop_inst, &mut c_p2);
        assert_ne!(c_p1.pixels, c_p2.pixels);

        // Progress screen (Screen::Progress) renders distinct Installing vs Upgrading release vs Upgrading SHA
        let mut st_prog_rel = st_rel.clone();
        st_prog_rel.screen = Screen::Progress {
            kind: ProgressKind::Upgrading,
            step_idx: 1,
            pct_override: Some(42),
            eta_secs_override: None,
        };
        let mut st_prog_dev = st_dev.clone();
        st_prog_dev.screen = Screen::Progress {
            kind: ProgressKind::Upgrading,
            step_idx: 1,
            pct_override: Some(42),
            eta_secs_override: None,
        };
        let mut st_prog_inst = st_dev.clone();
        st_prog_inst.screen = Screen::Progress {
            kind: ProgressKind::Installing,
            step_idx: 1,
            pct_override: Some(42),
            eta_secs_override: None,
        };
        let mut c_pr = Canvas::new();
        let mut c_pd = Canvas::new();
        let mut c_pi = Canvas::new();
        render_menu(&st_prog_rel, &mut c_pr);
        render_menu(&st_prog_dev, &mut c_pd);
        render_menu(&st_prog_inst, &mut c_pi);
        assert_ne!(c_pr.pixels, c_pd.pixels);
        assert_ne!(c_pd.pixels, c_pi.pixels);
        assert_ne!(c_pr.pixels, c_pi.pixels);

        // Standalone progress (Stage 2 /dev/fb0 path) renders vector arrow transition cleanly
        let s_inst = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Installing,
            os_name: "Greenlight 2.0.0",
            transition: None,
            pct: 50,
            step_label: "Installing",
            eta_label: Some("Less than 1 min remaining"),
            multi_minute_p1_copy: false,
            done: false,
            tip: None,
            version: "v2.0.0",
        });
        let s_upg_ver = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Upgrading,
            os_name: "Greenlight 2.1.0",
            transition: None,
            pct: 50,
            step_label: "Upgrading",
            eta_label: Some("Less than 1 min remaining"),
            multi_minute_p1_copy: false,
            done: false,
            tip: None,
            version: "v2.0.0",
        });
        let s_upg_sha = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Upgrading,
            os_name: "Greenlight 2.0.0",
            transition: Some(("fe329cde", "aab38211")),
            pct: 50,
            step_label: "Upgrading",
            eta_label: Some("Less than 1 min remaining"),
            multi_minute_p1_copy: false,
            done: false,
            tip: None,
            version: "v2.0.0",
        });
        let s_upg_long = render_standalone_progress(&StandaloneProgressFrame {
            kind: ProgressKind::Upgrading,
            os_name: "VeryLongCustomAutomotiveOsName32 2.0.0",
            transition: Some(("fe329cde", "aab38211")),
            pct: 50,
            step_label: "Upgrading",
            eta_label: None,
            multi_minute_p1_copy: false,
            done: false,
            tip: None,
            version: "v2.0.0",
        });
        assert_ne!(s_inst.pixels, s_upg_ver.pixels);
        assert_ne!(s_upg_ver.pixels, s_upg_sha.pixels);
        assert_ne!(s_inst.pixels, s_upg_sha.pixels);
        assert!(s_upg_sha.pixels.contains(&COL_FG));
        assert!(s_upg_sha.pixels.contains(&COL_AMBER));
        assert!(s_upg_long.pixels.contains(&COL_FG));
    }
}
