// SPDX-License-Identifier: GPL-3.0-or-later
//! Software `800×480` CMU display composer, crisp 5×7 bitmap font, and simulated FMVSS 111
//! Reverse camera test card for both headless `mzd-vm screenshot` and native `mzd-vm run --gui`.
#![forbid(unsafe_code)]

use crate::png::write_xrgb_png;
use mzd_protocol::{
    CameraSignalState, DISPLAY_SHM_FILE, DISPLAY_SHM_HEIGHT, DISPLAY_SHM_PIXEL_COUNT,
    DISPLAY_SHM_WIDTH, DisplayShmHost, MzdFlags, MzdStateShm, STATE_SHM_FILE, StateShmReader,
    endpoint_path,
};
use std::path::Path;

pub const CMU_W: usize = DISPLAY_SHM_WIDTH as usize;
pub const CMU_H: usize = DISPLAY_SHM_HEIGHT as usize;

/// Origin of the composed `800×480` CMU display frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSource {
    /// Live frame published by the Guest into `$MZD_SIM_DISPLAY_SHM` (with its sequence number).
    Guest(u32),
    /// Layer-1 `mzdd` DRM failover rendering the simulated Reverse camera test card.
    ReverseFailover,
    /// Virtual CMU splash shown before the Guest presents Frame 0 into `display.shm`.
    Waiting,
}

impl FrameSource {
    pub fn label(self) -> String {
        match self {
            FrameSource::Guest(seq) => format!("guest(seq={seq})"),
            FrameSource::ReverseFailover => "reverse-failover".to_string(),
            FrameSource::Waiting => "waiting".to_string(),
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
        render_reverse_test_card(fb, snap);
        return FrameSource::ReverseFailover;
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

/// Render an authentic `800×480` simulated FMVSS 111 backup camera test card when `mzdd` owns
/// `DRM_FAILOVER`.
///
/// Mirrors the real Mazda Connect Gen-1 OEM analog CVBS camera module, which etches straight
/// static perspective guidelines directly into the camera video feed (steering angle is shown
/// live in the HUD telemetry strip rather than curving the camera's fixed guidelines).
pub fn render_reverse_test_card(fb: &mut [u32], snap: &MzdStateShm) {
    let mut canvas = Canvas::new(fb, CMU_W, CMU_H);

    // Camera signal loss fail-safe (mirrors real mzdd ADV7182 no-signal black screen).
    if snap.camera_sig_state == CameraSignalState::NoSignal as u8 {
        canvas.clear(0x0E1014);
        canvas.fill_rect(0, 0, CMU_W, 44, 0x7A1818);
        canvas.draw_text(
            18,
            14,
            "REVERSE CAMERA FAILOVER - NO VIDEO SIGNAL",
            2,
            0xFFFFFF,
        );
        canvas.draw_rect(220, 175, 360, 120, 0xB83232);
        canvas.draw_text(278, 210, "NO CAMERA SIGNAL", 2, 0xFFCCCC);
        canvas.draw_text(244, 248, "CHECK SURROUNDINGS FOR SAFETY", 1, 0xCCCCCC);
        return;
    }

    // Full-width 7-bar SMPTE color calibration strip (spans cleanly edge-to-edge 0..800 px)
    let bars: [u32; 7] = [
        0xC0C0C0, 0xC4B428, 0x26B4BC, 0x28A83C, 0xA830A8, 0xB82E2E, 0x2B48B8,
    ];
    for (i, &col) in bars.iter().enumerate() {
        let x0 = (i * CMU_W) / bars.len();
        let x1 = ((i + 1) * CMU_W) / bars.len();
        canvas.fill_rect(x0, 42, x1 - x0, 126, col);
    }

    // Lower simulated rear-view pavement gradient with subtle horizon divider
    canvas.fill_rect(0, 168, CMU_W, 2, 0x10141C);
    for y in 170..CMU_H {
        let t = (y - 170) as u32;
        let shade = 26 + (t * 34 / 310);
        let row_col = (shade << 16) | ((shade + 3) << 8) | (shade + 8);
        canvas.fill_rect(0, y, CMU_W, 1, row_col);
    }
    // Subtle road distance ticks
    for &dy in &[220usize, 285, 365] {
        canvas.fill_rect(120, dy, CMU_W - 240, 2, 0x454D5C);
    }

    // Static straight OEM Gen-1 perspective guidelines (Red = close, Yellow = mid, Green = far)
    const CX: f32 = (CMU_W as f32) * 0.5;
    for side in [-1.0f32, 1.0f32] {
        for step in 0..234usize {
            let frac = step as f32 / 234.0; // 0 = near bumper (y=445), 1 = far (y=211)
            let y = 445 - step;
            let half_w = 275.0 - frac * 150.0;
            let x = (CX + side * half_w).round() as i32;
            let col = if frac < 0.30 {
                0xE53935 // Red danger zone (< 0.5 m)
            } else if frac < 0.65 {
                0xFBC02D // Yellow caution zone (~1.0 m)
            } else {
                0x43A047 // Green guidance zone (~2.0 m)
            };
            canvas.fill_rect((x - 3).max(0) as usize, y, 7, 2, col);
        }
    }
    // Static horizontal zone crossbars at 0.5 m (red) and 1.2 m (yellow)
    let draw_crossbar = |c: &mut Canvas<'_>, frac: f32, col: u32| {
        let y = (445.0 - frac * 234.0).round() as usize;
        let half_w = 275.0 - frac * 150.0;
        let x0 = (CX - half_w).round().clamp(0.0, (CMU_W - 1) as f32) as usize;
        let x1 = (CX + half_w).round().clamp(0.0, (CMU_W - 1) as f32) as usize;
        if x1 > x0 {
            c.fill_rect(x0, y, x1 - x0, 4, col);
        }
    };
    draw_crossbar(&mut canvas, 0.28, 0xE53935);
    draw_crossbar(&mut canvas, 0.63, 0xFBC02D);

    // Top translucent-style dark HUD strip
    let steer_deg = (f32::from(snap.steering_deg_x10) * 0.1).round() as i32;
    canvas.fill_rect(0, 0, CMU_W, 42, 0x10141C);
    canvas.fill_rect(12, 10, 14, 22, 0xE53935);
    canvas.draw_text(
        34,
        14,
        "SIMULATED REVERSE CAMERA (DRM FAILOVER)",
        2,
        0xFFFFFF,
    );
    let sig_str = match snap.camera_sig_state {
        2 => "LOCKED",
        1 => "NO SIG",
        _ => "AUTO",
    };
    let steer_str = if steer_deg == 0 {
        "0D".to_string()
    } else {
        format!("{steer_deg:+}D")
    };
    let hud_right = format!("CAM:{sig_str} STR:{steer_str}");
    let hud_w = Canvas::text_width(&hud_right, 1);
    canvas.draw_text(
        CMU_W.saturating_sub(hud_w + 14),
        17,
        &hud_right,
        1,
        0x9AD8FF,
    );

    // Bottom FMVSS 111 safety banner
    canvas.fill_rect(0, CMU_H - 34, CMU_W, 34, 0x10141C);
    let safety_msg = "CHECK SURROUNDINGS FOR SAFETY";
    let safety_x = CMU_W.saturating_sub(Canvas::text_width(safety_msg, 2)) / 2;
    canvas.draw_text(safety_x, CMU_H - 24, safety_msg, 2, 0xF5D042);
}

/// Render virtual CMU standby screen when `$MZD_SIM_DISPLAY_SHM` has `seq == 0`.
pub fn render_waiting_screen(fb: &mut [u32], snap: &MzdStateShm) {
    let mut canvas = Canvas::new(fb, CMU_W, CMU_H);
    let night = snap.is_night_mode();
    let bg = if night { 0x0B0E14 } else { 0x141B26 };
    let card = if night { 0x141923 } else { 0x1E2838 };
    let accent = if night { 0xC83E3B } else { 0x3A8EF6 };

    canvas.clear(bg);
    canvas.fill_rect(0, 0, CMU_W, 52, card);
    canvas.fill_rect(0, 52, CMU_W, 3, accent);
    canvas.draw_text(24, 18, "MZD-VM VIRTUAL CMU  800X480 @ 60 HZ", 2, 0xF0F4FA);

    canvas.fill_rect(64, 118, 672, 224, card);
    canvas.draw_rect(64, 118, 672, 224, accent);
    canvas.draw_text(132, 156, "WAITING FOR GUEST FRAMEBUFFER", 2, 0xFFFFFF);
    canvas.draw_text(
        118,
        204,
        "MMAP $MZD_SIM_DISPLAY_SHM TO RENDER AT 800X480",
        1,
        0xA8B8D0,
    );
    let telemetry = format!(
        "VOL {}/{}   BL {}%   BAT {:.1}V   NIGHT:{}   ACC:{}",
        snap.volume,
        snap.max_volume,
        snap.backlight_pct,
        f32::from(snap.battery_mv) / 1000.0,
        if night { "ON" } else { "OFF" },
        if snap.is_acc_on() { "ON" } else { "OFF" }
    );
    canvas.draw_text(118, 250, &telemetry, 1, 0x7ED0FF);
    canvas.draw_text(
        118,
        292,
        "TOGGLE REVERSE TO PREVIEW L1 DRM FAILOVER CAMERA",
        1,
        0xE6B85C,
    );
}

/// Lightweight bounds-checked `XRGB8888` software drawing canvas shared by `render.rs` and `gui.rs`.
pub struct Canvas<'a> {
    pub fb: &'a mut [u32],
    pub w: usize,
    pub h: usize,
}

impl<'a> Canvas<'a> {
    pub fn new(fb: &'a mut [u32], w: usize, h: usize) -> Self {
        Self { fb, w, h }
    }

    #[inline]
    pub fn clear(&mut self, color: u32) {
        self.fb[..self.w * self.h].fill(color & 0x00FF_FFFF);
    }

    #[inline]
    pub fn put_pixel(&mut self, x: usize, y: usize, color: u32) {
        if x < self.w && y < self.h {
            self.fb[y * self.w + x] = color & 0x00FF_FFFF;
        }
    }

    pub fn fill_rect(&mut self, x: usize, y: usize, rw: usize, rh: usize, color: u32) {
        let c = color & 0x00FF_FFFF;
        let x0 = x.min(self.w);
        let y0 = y.min(self.h);
        let x1 = x.saturating_add(rw).min(self.w);
        let y1 = y.saturating_add(rh).min(self.h);
        for row in y0..y1 {
            self.fb[row * self.w + x0..row * self.w + x1].fill(c);
        }
    }

    pub fn draw_rect(&mut self, x: usize, y: usize, rw: usize, rh: usize, color: u32) {
        if rw == 0 || rh == 0 {
            return;
        }
        self.fill_rect(x, y, rw, 2, color);
        self.fill_rect(x, y + rh.saturating_sub(2), rw, 2, color);
        self.fill_rect(x, y, 2, rh, color);
        self.fill_rect(x + rw.saturating_sub(2), y, 2, rh, color);
    }

    pub fn fill_circle(&mut self, cx: i32, cy: i32, r: i32, color: u32) {
        let r2 = r * r;
        let y0 = (cy - r).max(0);
        let y1 = (cy + r).min((self.h as i32) - 1);
        let x0 = (cx - r).max(0);
        let x1 = (cx + r).min((self.w as i32) - 1);
        let c = color & 0x00FF_FFFF;
        for py in y0..=y1 {
            let dy = py - cy;
            let dy2 = dy * dy;
            let row_off = (py as usize) * self.w;
            for px in x0..=x1 {
                let dx = px - cx;
                if dx * dx + dy2 <= r2 {
                    self.fb[row_off + px as usize] = c;
                }
            }
        }
    }

    pub fn draw_circle_ring(&mut self, cx: i32, cy: i32, r: i32, thickness: i32, color: u32) {
        let r_out2 = r * r;
        let r_in = (r - thickness).max(0);
        let r_in2 = r_in * r_in;
        let y0 = (cy - r).max(0);
        let y1 = (cy + r).min((self.h as i32) - 1);
        let x0 = (cx - r).max(0);
        let x1 = (cx + r).min((self.w as i32) - 1);
        let c = color & 0x00FF_FFFF;
        for py in y0..=y1 {
            let dy = py - cy;
            let dy2 = dy * dy;
            let row_off = (py as usize) * self.w;
            for px in x0..=x1 {
                let dx = px - cx;
                let d2 = dx * dx + dy2;
                if d2 <= r_out2 && d2 >= r_in2 {
                    self.fb[row_off + px as usize] = c;
                }
            }
        }
    }

    pub fn draw_line(&mut self, mut x0: i32, mut y0: i32, x1: i32, y1: i32, color: u32) {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            if x0 >= 0 && y0 >= 0 {
                self.put_pixel(x0 as usize, y0 as usize, color);
                self.put_pixel((x0 + 1) as usize, y0 as usize, color);
            }
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }

    /// Blit an `800×480` source buffer onto `(dst_x, dst_y)` of this canvas.
    pub fn blit(&mut self, dst_x: usize, dst_y: usize, src: &[u32], sw: usize, sh: usize) {
        let copy_w = sw.min(self.w.saturating_sub(dst_x));
        let copy_h = sh.min(self.h.saturating_sub(dst_y));
        for row in 0..copy_h {
            let s_off = row * sw;
            let d_off = (dst_y + row) * self.w + dst_x;
            self.fb[d_off..d_off + copy_w].copy_from_slice(&src[s_off..s_off + copy_w]);
        }
    }

    /// Draw crisp uppercase/ASCII 5×7 bitmap text at integer scale (`1`, `2`, `3`, ...).
    pub fn draw_text(&mut self, x: usize, y: usize, text: &str, scale: usize, color: u32) {
        let s = scale.max(1);
        let mut cx = x;
        for ch in text.bytes() {
            let glyph = glyph_5x7(ch.to_ascii_uppercase());
            for (row, &bits) in glyph.iter().enumerate() {
                for col in 0..5usize {
                    if (bits & (1 << (4 - col))) != 0 {
                        self.fill_rect(cx + col * s, y + row * s, s, s, color);
                    }
                }
            }
            cx = cx.saturating_add(6 * s);
        }
    }

    pub fn text_width(text: &str, scale: usize) -> usize {
        if text.is_empty() {
            return 0;
        }
        let s = scale.max(1);
        text.len() * 6 * s - s
    }
}

/// Crisp 5×7 bitmap glyphs (5 bits per row, MSB = left column).
fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        b'3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        b',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        b':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        b'/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b'+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        b'=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        b'%' => [0x19, 0x19, 0x02, 0x04, 0x08, 0x13, 0x13],
        b'(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        b')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        b'[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        b']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        b'$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        b'_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        b'@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        b'!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        b'?' => [0x0E, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
        b'#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        b'<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        b'>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        b'^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        b'|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        _ => [0x00; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_gui_and_render_glyphs_are_defined() {
        for ch in b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.,:/-+=%()[]$_@!?#<>^|" {
            assert_ne!(
                glyph_5x7(*ch),
                [0u8; 7],
                "missing 5x7 bitmap glyph for '{}'",
                *ch as char
            );
        }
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
}
