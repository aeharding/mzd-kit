// SPDX-License-Identifier: GPL-3.0-or-later
//! Software `800×480` CMU display composer, anti-aliased proportional Inter typography,
//! and simulated FMVSS 111 Reverse camera test card for both headless `mzd-vm screenshot`
//! and native `mzd-vm run --gui`.
#![forbid(unsafe_code)]

use crate::cam_shm::{CAM_SHM_SIM_H, CAM_SHM_SIM_W, encode_xrgb_to_rgb565_le};
use crate::png::write_xrgb_png;
use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use mzd_protocol::{
    CameraSignalState, DISPLAY_SHM_FILE, DISPLAY_SHM_HEIGHT, DISPLAY_SHM_PIXEL_COUNT,
    DISPLAY_SHM_WIDTH, DisplayShmHost, MzdFlags, MzdStateShm, STATE_SHM_FILE, StateShmReader,
    endpoint_path,
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

pub const CMU_W: usize = DISPLAY_SHM_WIDTH as usize;
pub const CMU_H: usize = DISPLAY_SHM_HEIGHT as usize;

/// Hard cap on cached anti-aliased glyph bitmaps.
const MAX_CACHED_GLYPHS: usize = 512;

/// Embedded SIL OFL-1.1 Inter proportional sans-serif faces (pure-Rust `ab_glyph`, zero C deps).
const INTER_REGULAR_TTF: &[u8] = include_bytes!("../assets/Inter-Regular.ttf");
const INTER_BOLD_TTF: &[u8] = include_bytes!("../assets/Inter-Bold.ttf");

/// Origin of the composed `800×480` CMU display frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSource {
    /// Live frame published by the Guest into `$MZD_SIM_DISPLAY_SHM` (with its raw seqlock seq).
    Guest(u32),
    /// Layer-1 `mzdd` DRM failover rendering the simulated Reverse camera test card.
    ReverseFailover,
    /// Layer-1 `mzdd` hosting `/bin/mzd-boot usb-prompt` over DRM after cooperative yield.
    BootPrompt,
    /// Virtual CMU splash shown before the Guest presents Frame 0 into `display.shm`.
    Waiting,
    /// Managed Guest process exited (clean ACC-Off shutdown or crash/evict).
    Stopped,
}

impl FrameSource {
    pub fn label(self) -> String {
        match self {
            FrameSource::Guest(seq) => format!("guest(seq={seq})"),
            FrameSource::ReverseFailover => "reverse-failover".to_string(),
            FrameSource::BootPrompt => "boot-prompt".to_string(),
            FrameSource::Waiting => "waiting".to_string(),
            FrameSource::Stopped => "stopped".to_string(),
        }
    }
}

/// Compose the live `800×480` CMU display framebuffer from `state.shm` + `display.shm`.
///
/// If `state.shm` indicates `MzdFlags::DRM_FAILOVER`, renders the simulated Reverse camera test
/// card (taking priority over Guest pixels exactly as `mzdd` does on car hardware!).
pub fn compose_display_frame(
    run_dir: &Path,
    display_host: Option<&DisplayShmHost>,
    fb: &mut [u32],
) -> Result<(FrameSource, MzdStateShm), String> {
    if fb.len() < DISPLAY_SHM_PIXEL_COUNT {
        return Err(format!(
            "framebuffer too small ({} < {DISPLAY_SHM_PIXEL_COUNT})",
            fb.len()
        ));
    }
    let snap = read_state_or_default(run_dir);
    let source = compose_from_snapshot(run_dir, display_host, &snap, &mut fb[..CMU_W * CMU_H]);
    Ok((source, snap))
}

/// Compose an `800×480` frame given an already-read `MzdStateShm` snapshot.
pub fn compose_from_snapshot(
    run_dir: &Path,
    display_host: Option<&DisplayShmHost>,
    snap: &MzdStateShm,
    fb: &mut [u32],
) -> FrameSource {
    if snap.is_drm_failover() {
        if snap.is_reverse() {
            render_reverse_test_card(fb, snap);
            return FrameSource::ReverseFailover;
        }
        render_boot_prompt_overlay(fb, snap);
        return FrameSource::BootPrompt;
    }

    let guest_seq = if let Some(host) = display_host {
        host.read_latest_xrgb(fb)
    } else {
        let disp_path = endpoint_path(run_dir, DISPLAY_SHM_FILE);
        DisplayShmHost::open_readonly(&disp_path)
            .ok()
            .and_then(|h| h.read_latest_xrgb(fb))
    };

    let source = if let Some(seq) = guest_seq {
        FrameSource::Guest(seq)
    } else {
        render_waiting_screen(fb, snap);
        FrameSource::Waiting
    };

    apply_display_optics(fb, snap);
    source
}

/// Capture the current `800×480` virtual CMU screen to a standard PNG file (100% headless).
pub fn capture_screenshot(
    run_dir: &Path,
    display_host: Option<&DisplayShmHost>,
    out_path: &Path,
) -> Result<FrameSource, String> {
    let mut fb = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    let (source, _snap) = compose_display_frame(run_dir, display_host, &mut fb)?;
    write_xrgb_png(out_path, DISPLAY_SHM_WIDTH, DISPLAY_SHM_HEIGHT, &fb)?;
    Ok(source)
}

pub fn read_state_or_default(run_dir: &Path) -> MzdStateShm {
    let shm_path = endpoint_path(run_dir, STATE_SHM_FILE);
    StateShmReader::open(&shm_path)
        .ok()
        .and_then(|r| r.try_read())
        .unwrap_or_default()
}

/// Apply `SCREEN_OFF`, `STEALTH_DARK`, `backlight_pct == 0`, and compositor `scrim_alpha`
/// (outside Reverse, which always overrides screen-off per FMVSS 111).
pub fn apply_display_optics(fb: &mut [u32], snap: &MzdStateShm) {
    if snap.is_reverse() {
        return;
    }
    if snap.has_flag(MzdFlags::SCREEN_OFF)
        || snap.has_flag(MzdFlags::STEALTH_DARK)
        || (snap.is_hal_ready() && snap.backlight_pct == 0)
    {
        fb.fill(0x0000_0000);
        return;
    }
    if snap.scrim_alpha > 0 {
        let keep = u32::from(255u8.saturating_sub(snap.scrim_alpha));
        for px in fb.iter_mut() {
            let r = (((*px >> 16) & 0xFF) * keep) >> 8;
            let g = (((*px >> 8) & 0xFF) * keep) >> 8;
            let b = ((*px & 0xFF) * keep) >> 8;
            *px = (r << 16) | (g << 8) | b;
        }
    }
}

// ---------------------------------------------------------------------------
// Cached Anti-Aliased Inter Font Engine (Zero Bitmap / Monospace Fonts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FontWeight {
    Regular,
    Bold,
}

#[derive(Debug, Clone, Copy)]
struct TextStyle {
    cap_px: f32,
    weight: FontWeight,
    color: u32,
}

impl TextStyle {
    const fn regular(cap_px: f32, color: u32) -> Self {
        Self {
            cap_px,
            weight: FontWeight::Regular,
            color,
        }
    }

    const fn bold(cap_px: f32, color: u32) -> Self {
        Self {
            cap_px,
            weight: FontWeight::Bold,
            color,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    weight: FontWeight,
    cap_px_x10: u16,
    ch: char,
}

struct CachedGlyph {
    offset_x: i32,
    offset_y: i32,
    width: usize,
    height: usize,
    advance: f32,
    alpha: Vec<u8>,
}

struct FontEngine {
    regular: FontRef<'static>,
    bold: FontRef<'static>,
    regular_h_at_100: f32,
    bold_h_at_100: f32,
    cache: Mutex<HashMap<GlyphKey, CachedGlyph>>,
}

impl FontEngine {
    fn global() -> &'static Self {
        static ENGINE: OnceLock<FontEngine> = OnceLock::new();
        ENGINE.get_or_init(|| {
            let regular = FontRef::try_from_slice(INTER_REGULAR_TTF)
                .expect("embedded Inter-Regular.ttf must be valid");
            let bold = FontRef::try_from_slice(INTER_BOLD_TTF)
                .expect("embedded Inter-Bold.ttf must be valid");
            let regular_h_at_100 = measure_cap_h_at_100(&regular);
            let bold_h_at_100 = measure_cap_h_at_100(&bold);
            Self {
                regular,
                bold,
                regular_h_at_100,
                bold_h_at_100,
                cache: Mutex::new(HashMap::with_capacity(256)),
            }
        })
    }

    fn face(&self, weight: FontWeight) -> (&FontRef<'static>, f32) {
        match weight {
            FontWeight::Regular => (&self.regular, self.regular_h_at_100),
            FontWeight::Bold => (&self.bold, self.bold_h_at_100),
        }
    }

    fn px_scale_for_cap(&self, weight: FontWeight, cap_px: f32) -> (f32, PxScale) {
        let clamped_cap = cap_px.max(10.0);
        let (_, h_at_100) = self.face(weight);
        let scale = (clamped_cap + 0.4) * (100.0 / h_at_100);
        (clamped_cap, PxScale::from(scale))
    }

    fn measure_width(&self, text: &str, cap_px: f32, weight: FontWeight) -> f32 {
        let (font, _) = self.face(weight);
        let (_, scale) = self.px_scale_for_cap(weight, cap_px);
        let scaled = font.as_scaled(scale);
        let mut width = 0.0f32;
        let mut prev = None;
        for ch in text.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev {
                width += scaled.kern(p, gid);
            }
            width += scaled.h_advance(gid);
            prev = Some(gid);
        }
        width
    }

    fn draw_text(
        &self,
        fb: &mut [u32],
        x: usize,
        top_y: usize,
        max_x: usize,
        text: &str,
        style: TextStyle,
    ) -> f32 {
        if x >= max_x || max_x == 0 {
            return 0.0;
        }
        let (font, _) = self.face(style.weight);
        let (clamped_cap, scale) = self.px_scale_for_cap(style.weight, style.cap_px);
        let cap_px_x10 = (clamped_cap * 10.0).round() as u16;
        let scaled = font.as_scaled(scale);
        let baseline_y = top_y as f32 + clamped_cap;
        let max_x_clamped = max_x.min(CMU_W);
        let max_x_f = max_x_clamped as f32;

        let mut cache = self.cache.lock().expect("mzd-vm font cache poisoned");
        let mut pen_x = x as f32;
        let mut prev_gid = None;

        for ch in text.chars() {
            let gid = font.glyph_id(ch);
            if let Some(p) = prev_gid {
                pen_x += scaled.kern(p, gid);
            }
            let key = GlyphKey {
                weight: style.weight,
                cap_px_x10,
                ch,
            };
            if !cache.contains_key(&key) && cache.len() >= MAX_CACHED_GLYPHS {
                cache.clear();
            }
            let glyph = cache
                .entry(key)
                .or_insert_with(|| rasterize_glyph(font, scale, ch));
            if pen_x + glyph.advance > max_x_f && pen_x > x as f32 {
                break;
            }
            if glyph.width > 0 && glyph.height > 0 {
                let gx0 = pen_x.round() as i32 + glyph.offset_x;
                let gy0 = baseline_y.round() as i32 + glyph.offset_y;
                for row in 0..glyph.height {
                    let dy = gy0 + row as i32;
                    if dy < 0 || dy >= CMU_H as i32 {
                        continue;
                    }
                    let row_off = (dy as usize) * CMU_W;
                    let src_row = row * glyph.width;
                    for col_i in 0..glyph.width {
                        let a = glyph.alpha[src_row + col_i];
                        if a == 0 {
                            continue;
                        }
                        let dx = gx0 + col_i as i32;
                        if dx < 0 || dx >= max_x_clamped as i32 {
                            continue;
                        }
                        let idx = row_off + dx as usize;
                        fb[idx] = if a == 255 {
                            style.color
                        } else {
                            blend_xrgb(fb[idx], style.color, a)
                        };
                    }
                }
            }
            pen_x += glyph.advance;
            prev_gid = Some(gid);
        }
        (pen_x - x as f32).max(0.0)
    }
}

fn measure_cap_h_at_100(font: &FontRef<'_>) -> f32 {
    let g = font
        .glyph_id('H')
        .with_scale_and_position(PxScale::from(100.0), ab_glyph::point(0.0, 0.0));
    font.outline_glyph(g)
        .map_or(60.0, |o| o.px_bounds().height().max(1.0))
}

fn rasterize_glyph(font: &FontRef<'_>, scale: PxScale, ch: char) -> CachedGlyph {
    let scaled = font.as_scaled(scale);
    let gid = font.glyph_id(ch);
    let advance = scaled.h_advance(gid);
    let glyph = gid.with_scale_and_position(scale, ab_glyph::point(0.0, 0.0));
    if let Some(outlined) = font.outline_glyph(glyph) {
        let bounds = outlined.px_bounds();
        let width = bounds.width().ceil().max(0.0) as usize;
        let height = bounds.height().ceil().max(0.0) as usize;
        let mut alpha = vec![0u8; width.saturating_mul(height)];
        outlined.draw(|gx, gy, cov| {
            let ix = gx as usize;
            let iy = gy as usize;
            if ix < width && iy < height {
                alpha[iy * width + ix] = (cov.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        });
        CachedGlyph {
            offset_x: bounds.min.x.floor() as i32,
            offset_y: bounds.min.y.floor() as i32,
            width,
            height,
            advance,
            alpha,
        }
    } else {
        CachedGlyph {
            offset_x: 0,
            offset_y: 0,
            width: 0,
            height: 0,
            advance,
            alpha: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Anti-Aliased Software Drawing Helpers
// ---------------------------------------------------------------------------

#[inline]
fn blend_xrgb(dst: u32, src: u32, alpha: u8) -> u32 {
    let a = u32::from(alpha);
    let inv = 255 - a;
    let sr = (src >> 16) & 0xFF;
    let sg = (src >> 8) & 0xFF;
    let sb = src & 0xFF;
    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;
    let r = (sr * a + dr * inv + 127) / 255;
    let g = (sg * a + dg * inv + 127) / 255;
    let b = (sb * a + db * inv + 127) / 255;
    (r << 16) | (g << 8) | b
}

fn fill_rect(fb: &mut [u32], x: usize, y: usize, rw: usize, rh: usize, color: u32) {
    let c = color & 0x00FF_FFFF;
    let x0 = x.min(CMU_W);
    let y0 = y.min(CMU_H);
    let x1 = x.saturating_add(rw).min(CMU_W);
    let y1 = y.saturating_add(rh).min(CMU_H);
    for row in y0..y1 {
        fb[row * CMU_W + x0..row * CMU_W + x1].fill(c);
    }
}

#[inline]
fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - hx;
    let qy = (py - cy).abs() - hy;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    let out_dist = (ox * ox + oy * oy).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

fn fill_rounded_rect(
    fb: &mut [u32],
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    radius: f32,
    color: u32,
) {
    if rw == 0 || rh == 0 {
        return;
    }
    let col = color & 0x00FF_FFFF;
    let r = radius.min(rw as f32 * 0.5).min(rh as f32 * 0.5).max(0.0);
    let x0 = x.min(CMU_W);
    let y0 = y.min(CMU_H);
    let x1 = x.saturating_add(rw).min(CMU_W);
    let y1 = y.saturating_add(rh).min(CMU_H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    if r <= 0.5 {
        fill_rect(fb, x, y, rw, rh, col);
        return;
    }

    let cx = x as f32 + rw as f32 * 0.5;
    let cy = y as f32 + rh as f32 * 0.5;
    let hx = rw as f32 * 0.5 - r;
    let hy = rh as f32 * 0.5 - r;
    let r_ceil = (r.ceil() as usize).saturating_add(1);
    let mid_y0 = y.saturating_add(r_ceil).min(y1);
    let mid_y1 = y
        .saturating_add(rh)
        .saturating_sub(r_ceil)
        .max(mid_y0)
        .min(y1);
    let mid_x0 = x.saturating_add(r_ceil).min(x1);
    let mid_x1 = x
        .saturating_add(rw)
        .saturating_sub(r_ceil)
        .max(mid_x0)
        .min(x1);

    for py in y0..y1 {
        let row_off = py * CMU_W;
        if py >= mid_y0 && py < mid_y1 {
            fb[row_off + x0..row_off + x1].fill(col);
            continue;
        }
        let fy = py as f32 + 0.5;
        if mid_x0 < mid_x1 {
            fb[row_off + mid_x0..row_off + mid_x1].fill(col);
        }
        for px in x0..mid_x0 {
            let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov >= 1.0 {
                fb[row_off + px] = col;
            } else if cov > 0.0 {
                fb[row_off + px] = blend_xrgb(fb[row_off + px], col, (cov * 255.0 + 0.5) as u8);
            }
        }
        for px in mid_x1..x1 {
            let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov >= 1.0 {
                fb[row_off + px] = col;
            } else if cov > 0.0 {
                fb[row_off + px] = blend_xrgb(fb[row_off + px], col, (cov * 255.0 + 0.5) as u8);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect(
    fb: &mut [u32],
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    radius: f32,
    stroke_w: f32,
    color: u32,
) {
    if rw == 0 || rh == 0 || stroke_w <= 0.0 {
        return;
    }
    let col = color & 0x00FF_FFFF;
    let r = radius.min(rw as f32 * 0.5).min(rh as f32 * 0.5).max(0.0);
    let x0 = x.min(CMU_W);
    let y0 = y.min(CMU_H);
    let x1 = x.saturating_add(rw).min(CMU_W);
    let y1 = y.saturating_add(rh).min(CMU_H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let cx = x as f32 + rw as f32 * 0.5;
    let cy = y as f32 + rh as f32 * 0.5;
    let hx = rw as f32 * 0.5 - r;
    let hy = rh as f32 * 0.5 - r;
    let band = (r.max(stroke_w).ceil() as usize).saturating_add(2);
    let edge = (stroke_w.ceil() as usize).saturating_add(2);

    let top_end = y.saturating_add(band).min(y1);
    let bot_start = y
        .saturating_add(rh)
        .saturating_sub(band)
        .max(top_end)
        .min(y1);
    let left_end = x.saturating_add(edge).min(x1);
    let right_start = x
        .saturating_add(rw)
        .saturating_sub(edge)
        .max(left_end)
        .min(x1);

    let mut plot = |px: usize, py: usize| {
        let d = rounded_rect_sdf(px as f32 + 0.5, py as f32 + 0.5, cx, cy, hx, hy, r);
        let outer = (0.5 - d).clamp(0.0, 1.0);
        let inner = (0.5 - (d + stroke_w)).clamp(0.0, 1.0);
        let cov = (outer - inner).clamp(0.0, 1.0);
        if cov > 0.0 {
            let idx = py * CMU_W + px;
            fb[idx] = if cov >= 1.0 {
                col
            } else {
                blend_xrgb(fb[idx], col, (cov * 255.0 + 0.5) as u8)
            };
        }
    };

    for py in y0..top_end {
        for px in x0..x1 {
            plot(px, py);
        }
    }
    for py in top_end..bot_start {
        for px in x0..left_end {
            plot(px, py);
        }
        for px in right_start..x1 {
            plot(px, py);
        }
    }
    for py in bot_start..y1 {
        for px in x0..x1 {
            plot(px, py);
        }
    }
}

fn fill_circle_aa(fb: &mut [u32], cx: f32, cy: f32, r: f32, color: u32) {
    let col = color & 0x00FF_FFFF;
    let x0 = (cx - r - 1.5).floor().max(0.0) as usize;
    let y0 = (cy - r - 1.5).floor().max(0.0) as usize;
    let x1 = ((cx + r + 1.5).ceil() as usize).min(CMU_W);
    let y1 = ((cy + r + 1.5).ceil() as usize).min(CMU_H);
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        let row_off = py * CMU_W;
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov >= 1.0 {
                fb[row_off + px] = col;
            } else if cov > 0.0 {
                fb[row_off + px] = blend_xrgb(fb[row_off + px], col, (cov * 255.0 + 0.5) as u8);
            }
        }
    }
}

fn draw_text_left(
    fb: &mut [u32],
    x: usize,
    top_y: usize,
    max_x: usize,
    text: &str,
    style: TextStyle,
) -> f32 {
    FontEngine::global().draw_text(fb, x, top_y, max_x, text, style)
}

fn draw_text_right(
    fb: &mut [u32],
    min_x: usize,
    right_x: usize,
    top_y: usize,
    text: &str,
    style: TextStyle,
) {
    let eng = FontEngine::global();
    let w = eng.measure_width(text, style.cap_px, style.weight).ceil() as usize;
    let x = right_x.saturating_sub(w).max(min_x);
    eng.draw_text(fb, x, top_y, right_x, text, style);
}

fn draw_text_centered(
    fb: &mut [u32],
    rect: (usize, usize, usize, usize),
    text: &str,
    style: TextStyle,
) {
    let (box_x, box_y, box_w, box_h) = rect;
    let eng = FontEngine::global();
    let tw = eng.measure_width(text, style.cap_px, style.weight).round() as usize;
    let tx = box_x + box_w.saturating_sub(tw) / 2;
    let ty = box_y + box_h.saturating_sub(style.cap_px.round() as usize) / 2;
    eng.draw_text(fb, tx, ty, box_x + box_w, text, style);
}

// ---------------------------------------------------------------------------
// Simulated FMVSS 111 Reverse Camera Test Card & Waiting Splash
// ---------------------------------------------------------------------------

/// Render the raw simulated Backup Camera scene (7-bar SMPTE color calibration strip, rear-view
/// pavement gradient, road distance ticks, anti-aliased OEM Gen-1 straight perspective guidelines,
/// and distance crossbars) with ZERO overlaid HUD text.
///
/// Shared between:
/// - `camera.shm` (`720×480` RGB565 for `CAP_REVERSE_RENDER = 1` Guests like `greenlightd`,
///   matching raw `mzd-cam` video so the Guest draws its own Reverse HUD cleanly without overlap)
/// - `cached_reverse_base_frame()` (`800×480` XRGB8888 for `caps = 0` Layer-1 DRM failover, which
///   adds the `"Backup Camera"` top strip and `"Check surroundings for safety"` bottom banner).
fn render_raw_camera_scene(fb: &mut [u32], width: usize, height: usize) {
    let fill_box = |buf: &mut [u32], x: usize, y: usize, rw: usize, rh: usize, color: u32| {
        let c = color & 0x00FF_FFFF;
        let x0 = x.min(width);
        let y0 = y.min(height);
        let x1 = x.saturating_add(rw).min(width);
        let y1 = y.saturating_add(rh).min(height);
        for row in y0..y1 {
            buf[row * width + x0..row * width + x1].fill(c);
        }
    };

    // Full-width 7-bar SMPTE color calibration strip (spans cleanly edge-to-edge 0..width)
    let bars: [u32; 7] = [
        0xC0C0C0, 0xC4B428, 0x26B4BC, 0x28A83C, 0xA830A8, 0xB82E2E, 0x2B48B8,
    ];
    for (i, &col) in bars.iter().enumerate() {
        let x0 = (i * width) / bars.len();
        let x1 = ((i + 1) * width) / bars.len();
        fill_box(fb, x0, 0, x1 - x0, 168.min(height), col);
    }

    // Lower simulated rear-view pavement gradient with subtle horizon divider
    fill_box(fb, 0, 168, width, 2, 0x10141C);
    for y in 170..height {
        let t = (y - 170) as u32;
        let denom = height.saturating_sub(170).max(1) as u32;
        let shade = 26 + (t * 34 / denom);
        let row_col = (shade << 16) | ((shade + 3) << 8) | (shade + 8);
        fill_box(fb, 0, y, width, 1, row_col);
    }

    // Subtle road distance ticks
    let tick_margin = (width * 120) / CMU_W;
    for &dy in &[220usize, 285, 365] {
        if dy + 2 <= height && width > tick_margin * 2 {
            fill_box(fb, tick_margin, dy, width - tick_margin * 2, 2, 0x454D5C);
        }
    }

    // Static straight OEM Gen-1 perspective guidelines (Red = close, Yellow = mid, Green = far),
    // smoothly anti-aliased along horizontal edges so rails have zero stair-stepping.
    let cx = (width as f32) * 0.5;
    let x_scale = (width as f32) / (CMU_W as f32);
    let rail_half_w = 3.5 * x_scale;
    for y in 211usize..=444.min(height.saturating_sub(1)) {
        let step = 445 - y;
        let frac = step as f32 / 234.0;
        let half_w = (275.0 - frac * 150.0) * x_scale;
        let col = if frac < 0.30 {
            0xE53935 // Red danger zone (< 0.5 m)
        } else if frac < 0.65 {
            0xFBC02D // Yellow caution zone (~1.0 m)
        } else {
            0x43A047 // Green guidance zone (~2.0 m)
        };
        let row_off = y * width;
        for side in [-1.0f32, 1.0f32] {
            let center_x = cx + side * half_w;
            let px0 = (center_x - rail_half_w - 1.5).floor().max(0.0) as usize;
            let px1 = ((center_x + rail_half_w + 1.5).ceil() as usize).min(width);
            for px in px0..px1 {
                let d = (px as f32 + 0.5 - center_x).abs() - rail_half_w;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov >= 1.0 {
                    fb[row_off + px] = col;
                } else if cov > 0.0 {
                    fb[row_off + px] = blend_xrgb(fb[row_off + px], col, (cov * 255.0 + 0.5) as u8);
                }
            }
        }
    }

    // Static horizontal zone crossbars at 0.5 m (red) and 1.2 m (yellow)
    let draw_crossbar = |buf: &mut [u32], frac: f32, col: u32| {
        let y = (445.0 - frac * 234.0).round() as usize;
        let half_w = (275.0 - frac * 150.0) * x_scale;
        let x0 = (cx - half_w).round().clamp(0.0, (width - 1) as f32) as usize;
        let x1 = (cx + half_w).round().clamp(0.0, (width - 1) as f32) as usize;
        if x1 > x0 {
            fill_box(buf, x0, y, x1 - x0, 4, col);
        }
    };
    draw_crossbar(fb, 0.28, 0xE53935);
    draw_crossbar(fb, 0.63, 0xFBC02D);
}

/// Pre-rendered raw `720×480` little-endian `RGB565` simulated Backup Camera frame (`691,200 B`)
/// published into `/run/mzd/camera.shm` for `CAP_REVERSE_RENDER = 1` Guests (zero HUD text baked
/// in, matching real `mzd-cam` raw camera video + OEM static etched guidelines).
pub fn cached_camera_shm_rgb565() -> &'static [u8] {
    static CAM_RGB565: OnceLock<Vec<u8>> = OnceLock::new();
    CAM_RGB565.get_or_init(|| {
        let w = CAM_SHM_SIM_W as usize;
        let h = CAM_SHM_SIM_H as usize;
        let mut fb = vec![0u32; w * h];
        render_raw_camera_scene(&mut fb, w, h);
        encode_xrgb_to_rgb565_le(&fb)
    })
}

/// Static pre-rendered `800×480` Reverse Camera base frame (7-bar SMPTE strip, pavement gradient,
/// road distance ticks, anti-aliased OEM Gen-1 straight guidelines, crossbars, bottom safety
/// banner, and left `"Backup Camera"` HUD). Cached once so live steering slider drags reduce to
/// a `< 0.1 ms` slice copy plus drawing the single right-side HUD telemetry text.
fn cached_reverse_base_frame() -> &'static [u32] {
    static BASE: OnceLock<Vec<u32>> = OnceLock::new();
    BASE.get_or_init(|| {
        let mut fb = vec![0u32; CMU_W * CMU_H];
        render_raw_camera_scene(&mut fb, CMU_W, CMU_H);

        // Top dark HUD strip (static left badge & title; right telemetry drawn per frame)
        fill_rect(&mut fb, 0, 0, CMU_W, 44, 0x10141C);
        fill_circle_aa(&mut fb, 22.0, 22.0, 5.5, 0xE53935);
        draw_text_left(
            &mut fb,
            36,
            14,
            360,
            "Backup Camera",
            TextStyle::bold(16.0, 0xF3F6FA),
        );

        // Bottom FMVSS 111 safety banner
        fill_rect(&mut fb, 0, CMU_H - 36, CMU_W, 36, 0x10141C);
        draw_text_centered(
            &mut fb,
            (0, CMU_H - 36, CMU_W, 36),
            "Check surroundings for safety",
            TextStyle::bold(16.5, 0xF5D042),
        );

        fb
    })
}

/// Static pre-rendered `800×480` Backup Camera No-Signal screen.
fn cached_reverse_no_signal_frame() -> &'static [u32] {
    static NO_SIG: OnceLock<Vec<u32>> = OnceLock::new();
    NO_SIG.get_or_init(|| {
        let mut fb = vec![0x0B0E14u32; CMU_W * CMU_H];
        fill_rect(&mut fb, 0, 0, CMU_W, 48, 0x8B1D24);
        fill_circle_aa(&mut fb, 26.0, 24.0, 5.5, 0xFFCDD2);
        draw_text_left(
            &mut fb,
            42,
            15,
            CMU_W - 20,
            "Backup Camera",
            TextStyle::bold(17.0, 0xFFFFFF),
        );

        fill_rounded_rect(&mut fb, 170, 156, 460, 160, 16.0, 0x161922);
        stroke_rounded_rect(&mut fb, 170, 156, 460, 160, 16.0, 1.5, 0xC02A33);
        draw_text_centered(
            &mut fb,
            (170, 194, 460, 34),
            "No Camera Signal",
            TextStyle::bold(26.0, 0xFFCDD2),
        );
        draw_text_centered(
            &mut fb,
            (170, 250, 460, 28),
            "Check surroundings for safety.",
            TextStyle::bold(16.5, 0xF5D042),
        );
        fb
    })
}

/// Render an authentic `800×480` simulated FMVSS 111 backup camera test card when `mzdd` owns
/// `DRM_FAILOVER`.
///
/// Mirrors the real Mazda Connect Gen-1 OEM analog CVBS camera module, which etches straight
/// static perspective guidelines directly into the camera video feed (steering angle is shown
/// live in the HUD telemetry strip rather than curving the camera's fixed guidelines).
pub fn render_reverse_test_card(fb: &mut [u32], snap: &MzdStateShm) {
    // Camera signal loss fail-safe (mirrors real mzdd ADV7182 no-signal black screen).
    if snap.camera_sig_state == CameraSignalState::NoSignal as u8 {
        fb[..CMU_W * CMU_H].copy_from_slice(cached_reverse_no_signal_frame());
        return;
    }

    fb[..CMU_W * CMU_H].copy_from_slice(cached_reverse_base_frame());

    // Live right-hand HUD telemetry (only region that varies with camera signal / steering angle)
    let steer_deg = (f32::from(snap.steering_deg_x10) * 0.1).round() as i32;
    let sig_str = match snap.camera_sig_state {
        2 => "Locked",
        1 => "No Signal",
        _ => "Auto",
    };
    let steer_str = if steer_deg == 0 {
        "0°".to_string()
    } else {
        format!("{steer_deg:+}°")
    };
    let hud_right = format!("Camera: {sig_str} · Steering: {steer_str}");
    draw_text_right(
        fb,
        460,
        CMU_W - 16,
        15,
        &hud_right,
        TextStyle::regular(14.5, 0x9AD8FF),
    );
}

/// Render simulated Layer-1 `mzd-boot usb-prompt` overlay when `DRM_FAILOVER` is active
/// outside Reverse.
pub fn render_boot_prompt_overlay(fb: &mut [u32], snap: &MzdStateShm) {
    let night = snap.is_night_mode();
    let bg = if night { 0x090D14 } else { 0x0F1724 };
    let bar = if night { 0x101724 } else { 0x162235 };
    let card = if night { 0x121A28 } else { 0x1A283F };
    let border = if night { 0x2F486B } else { 0x3A5E8C };

    fb[..CMU_W * CMU_H].fill(bg);
    fill_rect(fb, 0, 0, CMU_W, 56, bar);
    fill_rect(fb, 0, 56, CMU_W, 2, border);
    draw_text_left(
        fb,
        24,
        19,
        540,
        "USB OS Bundle Detected  ·  Boot Prompt",
        TextStyle::bold(18.0, 0xF3F6FA),
    );
    draw_text_right(
        fb,
        540,
        CMU_W - 24,
        20,
        "DRM Failover",
        TextStyle::regular(15.0, 0xF5C25C),
    );

    fill_rounded_rect(fb, 84, 108, 632, 272, 16.0, card);
    stroke_rounded_rect(fb, 84, 108, 632, 272, 16.0, 1.5, border);

    draw_text_centered(
        fb,
        (84, 138, 632, 34),
        "Verified USB OS Ready",
        TextStyle::bold(24.0, 0xFFFFFF),
    );
    draw_text_centered(
        fb,
        (84, 186, 632, 24),
        "Hosted by mzdd after non-lethal Guest DRM yield",
        TextStyle::regular(15.5, 0xA8B8D0),
    );

    fill_rect(fb, 128, 228, 544, 1, border);
    draw_text_centered(
        fb,
        (84, 248, 632, 24),
        "Try Live  ·  Install Fast-Boot  ·  Dismiss",
        TextStyle::bold(17.0, 0x7DD3FC),
    );
    draw_text_centered(
        fb,
        (84, 294, 632, 24),
        "Press Back to dismiss  ·  Reverse / motion / unplug preempts immediately",
        TextStyle::regular(14.5, 0xF5C25C),
    );
}

/// Render virtual CMU standby screen when `$MZD_SIM_DISPLAY_SHM` has `seq == 0`.
pub fn render_waiting_screen(fb: &mut [u32], snap: &MzdStateShm) {
    let night = snap.is_night_mode();
    let bg = if night { 0x090D14 } else { 0x0E1522 };
    let bar = if night { 0x101724 } else { 0x152033 };
    let card = if night { 0x121A28 } else { 0x18253A };
    let border = if night { 0x263A56 } else { 0x2D4B73 };
    let accent = if night { 0x7DD3FC } else { 0x58A6FF };

    fb[..CMU_W * CMU_H].fill(bg);
    fill_rect(fb, 0, 0, CMU_W, 56, bar);
    fill_rect(fb, 0, 56, CMU_W, 2, border);
    draw_text_left(
        fb,
        24,
        19,
        460,
        "Mazda Connect Gen-1  ·  Virtual CMU",
        TextStyle::bold(18.0, 0xF3F6FA),
    );
    draw_text_right(
        fb,
        480,
        CMU_W - 24,
        20,
        "800×480 @ 60 Hz",
        TextStyle::regular(16.0, 0x9EB0C8),
    );

    fill_rounded_rect(fb, 68, 114, 664, 260, 16.0, card);
    stroke_rounded_rect(fb, 68, 114, 664, 260, 16.0, 1.5, border);

    draw_text_centered(
        fb,
        (68, 148, 664, 34),
        "Waiting for Guest Framebuffer",
        TextStyle::bold(24.0, 0xFFFFFF),
    );
    draw_text_centered(
        fb,
        (68, 200, 664, 24),
        "Memory-map $MZD_SIM_DISPLAY_SHM to render at 800×480",
        TextStyle::regular(16.0, 0xA8B8D0),
    );

    fill_rect(fb, 112, 244, 576, 1, border);

    let telemetry = format!(
        "Volume {}/{}  ·  Backlight {}%  ·  {:.1} V  ·  Night: {}  ·  ACC: {}",
        snap.volume,
        snap.max_volume,
        snap.backlight_pct,
        f32::from(snap.battery_mv) / 1000.0,
        if night { "On" } else { "Off" },
        if snap.is_acc_on() { "On" } else { "Off" }
    );
    draw_text_centered(
        fb,
        (68, 264, 664, 24),
        &telemetry,
        TextStyle::regular(15.5, accent),
    );
    draw_text_centered(
        fb,
        (68, 314, 664, 24),
        "Toggle Reverse to preview Backup Camera",
        TextStyle::regular(15.5, 0xF5C25C),
    );
}

/// Render calm dark standby screen when the managed Guest OS has exited (ACC Off or stopped/crashed),
/// preventing stale frozen Guest pixels from lingering in the virtual CMU viewport.
pub fn render_stopped_screen(fb: &mut [u32], snap: &MzdStateShm, exit_code: i32) {
    let night = snap.is_night_mode();
    let bg = if night { 0x070709 } else { 0x09090B };
    let card = if night { 0x101014 } else { 0x131317 };
    let border = if !snap.is_acc_on() || exit_code == 0 {
        0x27272A
    } else {
        0x7F1D1D
    };

    fb[..CMU_W * CMU_H].fill(bg);
    fill_rounded_rect(fb, 150, 148, 500, 184, 14.0, card);
    stroke_rounded_rect(fb, 150, 148, 500, 184, 14.0, 1.5, border);

    if !snap.is_acc_on() {
        draw_text_centered(
            fb,
            (150, 186, 500, 34),
            "ACC Off",
            TextStyle::bold(28.0, 0xF4F4F5),
        );
        draw_text_centered(
            fb,
            (150, 238, 500, 24),
            "Turn ACC On or click Restart OS to start",
            TextStyle::regular(16.0, 0x8E8E93),
        );
        draw_text_centered(
            fb,
            (150, 276, 500, 22),
            "Reverse camera remains active",
            TextStyle::regular(14.5, 0x71717A),
        );
    } else {
        draw_text_centered(
            fb,
            (150, 182, 500, 34),
            "OS Stopped",
            TextStyle::bold(28.0, 0xF4F4F5),
        );
        let status_line = if exit_code == 0 {
            "Guest process exited cleanly".to_string()
        } else {
            format!("Guest process exited with code {exit_code}")
        };
        let status_color = if exit_code == 0 { 0xA1A1AA } else { 0xF87171 };
        draw_text_centered(
            fb,
            (150, 234, 500, 24),
            &status_line,
            TextStyle::regular(16.5, status_color),
        );
        draw_text_centered(
            fb,
            (150, 274, 500, 22),
            "Click Restart OS to relaunch",
            TextStyle::regular(15.0, 0x8E8E93),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inter_font_renders_proportional_anti_aliased_glyphs() {
        let eng = FontEngine::global();
        for weight in [FontWeight::Regular, FontWeight::Bold] {
            let w_wide = eng.measure_width("W", 18.0, weight);
            let w_narrow = eng.measure_width("i", 18.0, weight);
            assert!(
                w_wide > w_narrow * 2.0,
                "Inter {weight:?} must be proportional (W={w_wide}, i={w_narrow})"
            );
        }

        let mut probe = vec![0u32; CMU_W * CMU_H];
        draw_text_left(
            &mut probe,
            20,
            20,
            400,
            "Reverse 18°",
            TextStyle::bold(18.0, 0xFFFFFF),
        );
        let aa_shades = probe
            .iter()
            .filter(|&&px| px != 0 && px != 0xFFFFFF)
            .count();
        assert!(
            aa_shades >= 30,
            "expected smooth anti-aliased pixels on Inter camera label, got {aa_shades}"
        );
    }

    #[test]
    fn reverse_test_card_color_bars_span_full_width_edge_to_edge() {
        let snap = MzdStateShm {
            camera_sig_state: CameraSignalState::Locked as u8,
            ..MzdStateShm::default()
        };
        let mut fb = vec![0u32; CMU_W * CMU_H];
        render_reverse_test_card(&mut fb, &snap);

        let bar_y = 100;
        assert_eq!(fb[bar_y * CMU_W], 0xC0C0C0, "left edge must be silver bar");
        assert_eq!(
            fb[bar_y * CMU_W + (CMU_W - 1)],
            0x2B48B8,
            "right edge must be blue bar (no dark right gap)"
        );
    }

    #[test]
    fn reverse_test_card_guidelines_are_static_and_symmetric_across_steering() {
        let mut snap0 = MzdStateShm {
            camera_sig_state: CameraSignalState::Locked as u8,
            steering_deg_x10: 0,
            ..MzdStateShm::default()
        };
        let mut fb0 = vec![0u32; CMU_W * CMU_H];
        render_reverse_test_card(&mut fb0, &snap0);

        snap0.steering_deg_x10 = 280; // +28.0 deg
        let mut fb28 = vec![0u32; CMU_W * CMU_H];
        render_reverse_test_card(&mut fb28, &snap0);

        // Lower OEM guideline zone (y = 200..445) must remain straight & static.
        assert_eq!(
            &fb0[200 * CMU_W..445 * CMU_W],
            &fb28[200 * CMU_W..445 * CMU_W],
            "OEM Gen-1 camera guidelines must stay static regardless of steering angle"
        );
        // Top HUD strip (y = 0..42) must still reflect live steering telemetry.
        assert_ne!(
            &fb0[0..42 * CMU_W],
            &fb28[0..42 * CMU_W],
            "HUD telemetry strip must still update with live steering angle"
        );
    }

    #[test]
    fn reverse_hud_labels_have_generous_separation_at_widest_values() {
        let eng = FontEngine::global();
        let left_end = 36.0 + eng.measure_width("Backup Camera", 16.0, FontWeight::Bold);
        let right_w = eng.measure_width(
            "Camera: No Signal · Steering: -45°",
            14.5,
            FontWeight::Regular,
        );
        let right_start = (CMU_W - 16) as f32 - right_w;
        assert!(
            right_start - left_end >= 60.0,
            "Reverse HUD labels too close: left_end={left_end:.1}, right_start={right_start:.1}"
        );
    }

    #[test]
    fn cached_camera_shm_rgb565_matches_720x480_smpte_and_guidelines() {
        use crate::cam_shm::{CAM_SHM_SIM_FRAME_BYTES, xrgb8888_to_rgb565};
        let bytes = cached_camera_shm_rgb565();
        assert_eq!(bytes.len(), CAM_SHM_SIM_FRAME_BYTES);
        let px_at = |x: usize, y: usize| -> u16 {
            let off = (y * (CAM_SHM_SIM_W as usize) + x) * 2;
            u16::from_le_bytes([bytes[off], bytes[off + 1]])
        };
        // Full-width SMPTE strip starts cleanly at top edge (no dark HUD bar baked in).
        assert_eq!(px_at(0, 10), xrgb8888_to_rgb565(0xC0C0C0));
        assert_eq!(
            px_at((CAM_SHM_SIM_W as usize) - 1, 10),
            xrgb8888_to_rgb565(0x2B48B8)
        );
        // Bottom row is clean pavement gradient (no yellow banner text baked in).
        assert_ne!(px_at(360, 470), xrgb8888_to_rgb565(0xF5D042));
    }

    #[test]
    fn stopped_screen_distinguishes_acc_off_and_os_stopped() {
        let mut fb_acc_off = vec![0u32; CMU_W * CMU_H];
        let snap_off = MzdStateShm {
            flags: MzdFlags::HAL_READY,
            ..MzdStateShm::default()
        };
        render_stopped_screen(&mut fb_acc_off, &snap_off, 0);

        let mut fb_crashed = vec![0u32; CMU_W * CMU_H];
        let snap_on = MzdStateShm {
            flags: MzdFlags::HAL_READY | MzdFlags::ACC_ON,
            ..MzdStateShm::default()
        };
        render_stopped_screen(&mut fb_crashed, &snap_on, 137);

        assert_ne!(
            fb_acc_off, fb_crashed,
            "ACC Off and crashed OS Stopped screens must render distinct overlays"
        );
        assert!(
            fb_acc_off.contains(&0xF4F4F5),
            "stopped screen must render crisp Inter foreground typography"
        );
    }

    #[test]
    fn compose_renders_boot_prompt_when_drm_failover_active_outside_reverse() {
        let snap = MzdStateShm {
            flags: MzdFlags::HAL_READY | MzdFlags::ACC_ON | MzdFlags::DRM_FAILOVER,
            ..MzdStateShm::default()
        };
        let mut fb = vec![0u32; CMU_W * CMU_H];
        let src = compose_from_snapshot(Path::new("/nonexistent"), None, &snap, &mut fb);
        assert_eq!(src, FrameSource::BootPrompt);
        assert_eq!(src.label(), "boot-prompt");
        assert!(
            fb.iter().any(|&px| px != 0 && px != 0x0F1724),
            "boot prompt overlay must render visible UI"
        );
    }
}
