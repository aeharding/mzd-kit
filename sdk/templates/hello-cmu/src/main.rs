// SPDX-License-Identifier: GPL-3.0-or-later
//! `hello-cmu` — Minimal copy-pasteable Layer-2 Guest starter for `mzd-kit`.
//!
//! Demonstrates the core `/run/mzd/*` binary C-ABI contracts and `mzd-display::Display`:
//! 1. Unified 2D `800×480` framebuffer via `mzd_display::Display::open()` (renders identically
//!    in `mzd-vm` via `$MZD_SIM_DISPLAY_SHM` and on physical Mazda3 7" LVDS glass via
//!    `$MZD_DRM_DEVICE`, with clean `EvtYieldDrmMaster` Reverse handoff).
//! 2. `< 50 ns` zero-syscall Reverse & telemetry polling via `/run/mzd/state.shm`.
//! 3. `< 5 us` 16-byte binary Commander/Volume rotary, button, & touch via `/run/mzd/input.sock`.
//! 4. Binary C-ABI + TLV control commands & ACK verification via `/run/mzd/hal.sock`.
//! 5. Readiness handoff via `CmdGuestReady` (Layer 1 `mzdd` owns & atomically writes
//!    `/run/mzd/healthy`), and `< 250 ms` ACC-OFF quiesce via `CmdPowerdownReady`.

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use mzd_display::{Display, DisplayError};
use mzd_protocol::{
    endpoint_path, runtime_dir, AckStatus, AudioStream, CameraSignalState, CarKey, DrmYieldReason,
    HalClient, HalCommand, HalEvent, HalFrame, InputClient, InputKind, InputPhase, MzdFlags,
    MzdInputEvent, MzdStateShm, ProtocolError, RadioBand, RotaryId, StateShmReader,
    DISPLAY_SHM_HEIGHT, DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_WIDTH, HAL_SOCK_FILE, INPUT_SOCK_FILE,
    STATE_SHM_FILE,
};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    STOP.store(false, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

/// ISO 15008 minimum cap-height on 7.0" 800x480 133-PPI TN-LVDS (`docs/mazda-ux-invariants.md`).
const ISO15008_MIN_TEXT_PX: usize = 22;
/// Quiescent Neutral Slate for benign muted audio (`docs/mazda-ux-invariants.md` §5 — never red).
const MUTED_SLATE_XRGB: u32 = 0x94A3B8;
/// Hard cap on cached anti-aliased glyph masks (`docs/HARDWARE_GUIDANCE.md` §3).
const MAX_CACHED_GLYPHS: usize = 512;
/// Swipeable horizontal carousel configuration (Page 0: Media & Sliders, Page 1: Vehicle, Page 2: Stage).
const CAROUSEL_PAGES: usize = 3;
const CAROUSEL_TOP_Y: i32 = 74;
const CAROUSEL_BOT_Y: i32 = 378;
const CAROUSEL_SPRING_K: f32 = 280.0;
const CAROUSEL_SPRING_DAMP: f32 = 33.5; // critically damped (~2 * sqrt(280))
const STAGE_SPRING_K: f32 = 260.0;
const STAGE_SPRING_DAMP: f32 = 32.0;

/// Page 0 slider & Page 2 cabin pad geometry (`800×480` CMU logical coordinates).
const SLIDER_X: i32 = 428;
const SLIDER_W: i32 = 332;
const VOL_BAR_Y: i32 = 128;
const BL_BAR_Y: i32 = 206;
const SLIDER_H: i32 = 24;
const STAGE_PAD_X: i32 = 44;
const STAGE_PAD_Y: i32 = 98;
const STAGE_PAD_W: i32 = 396;
const STAGE_PAD_H: i32 = 256;
const STAGE_CENTER_BTN_X: i32 = 504;
const STAGE_CENTER_BTN_Y: i32 = 294;
const STAGE_CENTER_BTN_W: i32 = 252;
const STAGE_CENTER_BTN_H: i32 = 58;

/// Embedded SIL OFL-1.1 Inter proportional sans-serif faces (pure-Rust `ab_glyph`, zero C deps).
const INTER_REGULAR_TTF: &[u8] = include_bytes!("../assets/Inter-Regular.ttf");
const INTER_BOLD_TTF: &[u8] = include_bytes!("../assets/Inter-Bold.ttf");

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

    /// Convert a desired cap-height in pixels (clamped to the ISO 15008 `>= 22 px` floor)
    /// into an `ab_glyph::PxScale` calibrated to this face's true `'H'` outline height.
    fn px_scale_for_cap(&self, weight: FontWeight, cap_px: f32) -> (f32, PxScale) {
        let clamped_cap = cap_px.max(ISO15008_MIN_TEXT_PX as f32);
        let (_, h_at_100) = self.face(weight);
        // Add 0.6 px compensation so anti-aliased stroke bounds stay strictly >= ISO 15008 floor.
        let scale = (clamped_cap + 0.6) * (100.0 / h_at_100);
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

    #[allow(clippy::too_many_arguments)]
    fn draw_text_i32(
        &self,
        pixels: &mut [u32],
        x: i32,
        top_y: i32,
        min_x: i32,
        max_x: i32,
        text: &str,
        style: TextStyle,
    ) -> f32 {
        const W: i32 = DISPLAY_SHM_WIDTH as i32;
        const H: i32 = DISPLAY_SHM_HEIGHT as i32;
        let clip_min = min_x.clamp(0, W);
        let clip_max = max_x.clamp(0, W);
        if clip_min >= clip_max || x >= clip_max {
            return 0.0;
        }
        let (font, _) = self.face(style.weight);
        let (clamped_cap, scale) = self.px_scale_for_cap(style.weight, style.cap_px);
        let cap_px_x10 = (clamped_cap * 10.0).round() as u16;
        let scaled = font.as_scaled(scale);
        let baseline_y = top_y as f32 + clamped_cap;
        let max_x_f = max_x as f32;

        let mut cache = self.cache.lock().expect("font glyph cache poisoned");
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
                if gx0 + glyph.width as i32 > clip_min && gx0 < clip_max {
                    for row in 0..glyph.height {
                        let dy = gy0 + row as i32;
                        if !(0..H).contains(&dy) {
                            continue;
                        }
                        let row_off = (dy as usize) * (W as usize);
                        let src_row = row * glyph.width;
                        for col_i in 0..glyph.width {
                            let a = glyph.alpha[src_row + col_i];
                            if a == 0 {
                                continue;
                            }
                            let dx = gx0 + col_i as i32;
                            if dx < clip_min || dx >= clip_max {
                                continue;
                            }
                            let idx = row_off + dx as usize;
                            pixels[idx] = if a == 255 {
                                style.color
                            } else {
                                blend_xrgb(pixels[idx], style.color, a)
                            };
                        }
                    }
                }
            }
            pen_x += glyph.advance;
            prev_gid = Some(gid);
        }
        (pen_x - x as f32).max(0.0)
    }

    fn draw_text(
        &self,
        pixels: &mut [u32],
        x: usize,
        top_y: usize,
        max_x: usize,
        text: &str,
        style: TextStyle,
    ) -> f32 {
        self.draw_text_i32(pixels, x as i32, top_y as i32, 0, max_x as i32, text, style)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveGesture {
    None,
    VolumeSlider,
    BacklightSlider,
    StagePad,
    CarouselSwipe,
}

/// Live dashboard state rendered via `mzd_display::Display` (both `mzd-vm` and Mazda3 7" LVDS).
struct DashboardState {
    started: Instant,
    band: RadioBand,
    freq_khz: u32,
    station: String,
    last_input: String,
    frame_count: u32,
    // Swipeable 3-page carousel with 1:1 finger tracking + 60 fps critically-damped spring settle.
    carousel_pos: f32,
    carousel_vel: f32,
    target_page: usize,
    // Directly touch-draggable Volume & Backlight slider fractional override while dragging.
    vol_drag_frac: Option<f32>,
    vol_drag_level: Option<u8>,
    bl_drag_frac: Option<f32>,
    bl_drag_pct: Option<u8>,
    // Page 2 Bose Balance/Fader 2D draggable cabin puck (`-1.0..=1.0` in both axes).
    stage_x: f32,
    stage_y: f32,
    stage_vx: f32,
    stage_vy: f32,
    stage_centering: bool,
    // Active touch gesture tracking.
    gesture: ActiveGesture,
    drag_start_x: i16,
    drag_start_pos: f32,
    drag_start_page: usize,
    last_drag_x: i16,
    last_drag_at: Instant,
    swipe_vel: f32,
    last_anim_at: Instant,
}

impl Default for DashboardState {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            band: RadioBand::Fm,
            freq_khz: 89_900,
            station: "MZD-FM".to_string(),
            last_input: "Swipe pages or drag Volume / Backlight".to_string(),
            frame_count: 0,
            carousel_pos: 0.0,
            carousel_vel: 0.0,
            target_page: 0,
            vol_drag_frac: None,
            vol_drag_level: None,
            bl_drag_frac: None,
            bl_drag_pct: None,
            stage_x: 0.0,
            stage_y: 0.0,
            stage_vx: 0.0,
            stage_vy: 0.0,
            stage_centering: false,
            gesture: ActiveGesture::None,
            drag_start_x: 0,
            drag_start_pos: 0.0,
            drag_start_page: 0,
            last_drag_x: 0,
            last_drag_at: now,
            swipe_vel: 0.0,
            last_anim_at: now,
        }
    }
}

impl DashboardState {
    fn is_animating(&self) -> bool {
        let carousel_moving = self.gesture != ActiveGesture::CarouselSwipe
            && ((self.carousel_pos - self.target_page as f32).abs() > 0.0005
                || self.carousel_vel.abs() > 0.002);
        carousel_moving || self.stage_centering
    }

    /// Advance 60 fps critically-damped spring animations by `dt` seconds.
    /// Snaps cleanly to exact resting targets once settled so idle CPU returns to ~0%.
    fn step_animations(&mut self, dt: f32) {
        let dt = dt.clamp(0.001, 0.033);
        if self.gesture != ActiveGesture::CarouselSwipe {
            let target = self.target_page as f32;
            let disp = self.carousel_pos - target;
            if disp.abs() <= 0.0005 && self.carousel_vel.abs() <= 0.002 {
                self.carousel_pos = target;
                self.carousel_vel = 0.0;
            } else {
                let acc = -CAROUSEL_SPRING_K * disp - CAROUSEL_SPRING_DAMP * self.carousel_vel;
                self.carousel_vel += acc * dt;
                self.carousel_pos += self.carousel_vel * dt;
                if (self.carousel_pos - target).abs() <= 0.0005 && self.carousel_vel.abs() <= 0.01 {
                    self.carousel_pos = target;
                    self.carousel_vel = 0.0;
                }
            }
        }
        if self.stage_centering {
            let ax = -STAGE_SPRING_K * self.stage_x - STAGE_SPRING_DAMP * self.stage_vx;
            let ay = -STAGE_SPRING_K * self.stage_y - STAGE_SPRING_DAMP * self.stage_vy;
            self.stage_vx += ax * dt;
            self.stage_vy += ay * dt;
            self.stage_x += self.stage_vx * dt;
            self.stage_y += self.stage_vy * dt;
            if self.stage_x.abs() <= 0.002
                && self.stage_y.abs() <= 0.002
                && self.stage_vx.abs() <= 0.01
                && self.stage_vy.abs() <= 0.01
            {
                self.stage_x = 0.0;
                self.stage_y = 0.0;
                self.stage_vx = 0.0;
                self.stage_vy = 0.0;
                self.stage_centering = false;
            }
        }
    }

    fn set_target_page(&mut self, page: usize, now: Instant) {
        self.target_page = page.min(CAROUSEL_PAGES - 1);
        self.last_anim_at = now;
    }
}

/// Snapshot of every visible datum on the `800×480` dashboard so idle event-loop ticks
/// skip redundant full-framebuffer software redraws (near-0% idle CPU).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RenderFingerprint {
    flags: u32,
    battery_mv: u16,
    volume: u8,
    max_volume: u8,
    backlight_pct: u8,
    gear: u8,
    speed_kph_x10: u16,
    steering_deg_x10: i16,
    camera_sig_state: u8,
    state_seq: u32,
    band: RadioBand,
    freq_khz: u32,
    station: String,
    last_input: String,
    elapsed_secs: u64,
    carousel_px: i32,
    vol_drag_px: i16,
    bl_drag_px: i16,
    stage_x_px: i16,
    stage_y_px: i16,
    gesture: ActiveGesture,
}

impl RenderFingerprint {
    fn capture(snap: &MzdStateShm, ui: &DashboardState) -> Self {
        Self {
            flags: snap.flags,
            battery_mv: snap.battery_mv,
            volume: snap.volume,
            max_volume: snap.max_volume,
            backlight_pct: snap.backlight_pct,
            gear: snap.gear,
            speed_kph_x10: snap.speed_kph_x10,
            steering_deg_x10: snap.steering_deg_x10,
            camera_sig_state: snap.camera_sig_state,
            state_seq: snap.seq,
            band: ui.band,
            freq_khz: ui.freq_khz,
            station: ui.station.clone(),
            last_input: ui.last_input.clone(),
            elapsed_secs: ui.started.elapsed().as_secs(),
            carousel_px: (ui.carousel_pos * DISPLAY_SHM_WIDTH as f32).round() as i32,
            vol_drag_px: ui
                .vol_drag_frac
                .map_or(-1, |f| (f * SLIDER_W as f32).round() as i16),
            bl_drag_px: ui
                .bl_drag_frac
                .map_or(-1, |f| (f * SLIDER_W as f32).round() as i16),
            stage_x_px: (ui.stage_x * 200.0).round() as i16,
            stage_y_px: (ui.stage_y * 200.0).round() as i16,
            gesture: ui.gesture,
        }
    }
}

/// Unified pure-2D `800×480` framebuffer backed by `mzd_display::Display` (`$MZD_SIM_DISPLAY_SHM`
/// under `mzd-vm`, or pure-`libc` DRM dumb buffers on `$MZD_DRM_DEVICE` on real Mazda hardware).
struct GuestDisplay {
    display: Display,
    canvas: Vec<u32>,
    scanout: Vec<u32>,
}

impl GuestDisplay {
    fn open() -> Option<Self> {
        match Display::open() {
            Ok(display) => Some(Self::from_display(display)),
            Err(DisplayError::NoBackend(_)) => None,
            Err(e) => {
                eprintln!("[hello-cmu] warn: display unavailable, running headless: {e}");
                None
            }
        }
    }

    #[cfg(test)]
    fn open_sim_shm(path: &Path) -> Option<Self> {
        match Display::open_sim_shm(path) {
            Ok(display) => Some(Self::from_display(display)),
            Err(e) => {
                eprintln!(
                    "[hello-cmu] warn: failed to open display.shm {}: {e}",
                    path.display()
                );
                None
            }
        }
    }

    fn from_display(display: Display) -> Self {
        let w = display.width() as usize;
        let h = display.height() as usize;
        println!(
            "[hello-cmu] display ready: {:?} {}x{} ({})",
            display.backend(),
            w,
            h,
            display.device_path().display()
        );
        let scanout = if w == DISPLAY_SHM_WIDTH as usize && h == DISPLAY_SHM_HEIGHT as usize {
            Vec::new()
        } else {
            vec![0u32; w.saturating_mul(h)]
        };
        Self {
            display,
            canvas: vec![0u32; DISPLAY_SHM_PIXEL_COUNT],
            scanout,
        }
    }

    fn render_and_present(&mut self, snap: &MzdStateShm, ui: &mut DashboardState) {
        if !self.display.is_master() {
            return;
        }
        render_dashboard_pixels(&mut self.canvas, snap, ui);
        let res = if self.scanout.is_empty() {
            self.display.present_xrgb8888(&self.canvas)
        } else {
            let dw = self.display.width() as usize;
            let dh = self.display.height() as usize;
            let sw = DISPLAY_SHM_WIDTH as usize;
            let sh = DISPLAY_SHM_HEIGHT as usize;
            let copy_w = dw.min(sw);
            let copy_h = dh.min(sh);
            self.scanout.fill(0);
            for y in 0..copy_h {
                self.scanout[y * dw..y * dw + copy_w]
                    .copy_from_slice(&self.canvas[y * sw..y * sw + copy_w]);
            }
            self.display.present_xrgb8888(&self.scanout)
        };
        if let Err(e) = res {
            eprintln!("[hello-cmu] warn: display present failed: {e}");
        }
    }

    fn drop_master(&mut self) {
        if let Err(e) = self.display.drop_master() {
            eprintln!("[hello-cmu] warn: drop_master failed: {e}");
        }
    }

    fn reclaim_master(&mut self) -> bool {
        match self.display.reclaim_master() {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[hello-cmu] warn: reclaim_master failed: {e}");
                false
            }
        }
    }
}

/// Cooperative `EvtYieldDrmMaster` -> `CmdDrmYielded` -> `CmdClaimDrmMaster` state machine.
///
/// Strictly non-blocking in the main event loop and prevents racing `mzdd` during the brief window
/// between sending `CmdDrmYielded` and `mzdd` setting `MzdFlags::DRM_FAILOVER` in `state.shm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrmYieldState {
    Holding,
    WaitingYieldAck {
        reason: DrmYieldReason,
        ack_id: u32,
        yielded_at: Instant,
    },
    Yielded {
        reason: DrmYieldReason,
        acked_at: Instant,
        saw_failover: bool,
    },
    WaitingClaimAck {
        reason: DrmYieldReason,
        ack_id: u32,
        sent_at: Instant,
    },
}

impl DrmYieldState {
    fn begin_yield(&mut self, reason: DrmYieldReason, ack_id: u32, now: Instant) {
        *self = Self::WaitingYieldAck {
            reason,
            ack_id,
            yielded_at: now,
        };
    }

    fn begin_claim(&mut self, ack_id: u32, now: Instant) {
        let reason = match *self {
            Self::Yielded { reason, .. } | Self::WaitingClaimAck { reason, .. } => reason,
            _ => DrmYieldReason::Reverse,
        };
        *self = Self::WaitingClaimAck {
            reason,
            ack_id,
            sent_at: now,
        };
    }

    /// Handle an incoming `HalFrame::Ack`. Returns `true` when `CmdClaimDrmMaster` was acked `Ok`
    /// and the caller should immediately invoke `reclaim_master()` (or open `Display`).
    fn on_ack(&mut self, id: u32, status: AckStatus, snap: &MzdStateShm, now: Instant) -> bool {
        match *self {
            Self::WaitingYieldAck { reason, ack_id, .. } if id == ack_id => {
                *self = Self::Yielded {
                    reason,
                    acked_at: now,
                    saw_failover: snap.is_drm_failover(),
                };
                false
            }
            Self::WaitingClaimAck { reason, ack_id, .. } if id == ack_id => {
                if status == AckStatus::Ok {
                    true
                } else {
                    *self = Self::Yielded {
                        reason,
                        acked_at: now,
                        saw_failover: snap.is_drm_failover(),
                    };
                    false
                }
            }
            _ => false,
        }
    }

    fn is_ready_to_claim(&mut self, snap: &MzdStateShm, now: Instant) -> bool {
        match *self {
            Self::Holding => false,
            Self::WaitingYieldAck {
                reason, yielded_at, ..
            } => {
                if snap.is_drm_failover() {
                    *self = Self::Yielded {
                        reason,
                        acked_at: now,
                        saw_failover: true,
                    };
                } else if now.saturating_duration_since(yielded_at) >= Duration::from_millis(500) {
                    *self = Self::Yielded {
                        reason,
                        acked_at: now,
                        saw_failover: false,
                    };
                }
                false
            }
            Self::WaitingClaimAck {
                reason, sent_at, ..
            } => {
                if now.saturating_duration_since(sent_at) >= Duration::from_millis(500) {
                    *self = Self::Yielded {
                        reason,
                        acked_at: now,
                        saw_failover: snap.is_drm_failover(),
                    };
                }
                false
            }
            Self::Yielded {
                reason,
                acked_at,
                ref mut saw_failover,
            } => {
                if snap.is_drm_failover() {
                    *saw_failover = true;
                    return false;
                }
                if reason == DrmYieldReason::Reverse && snap.is_reverse() {
                    return false;
                }
                if !*saw_failover
                    && now.saturating_duration_since(acked_at) < Duration::from_millis(250)
                {
                    return false;
                }
                true
            }
        }
    }

    fn mark_reclaimed(&mut self) {
        *self = Self::Holding;
    }
}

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

fn fill_rect(pixels: &mut [u32], x: usize, y: usize, rw: usize, rh: usize, col: u32) {
    const W: usize = DISPLAY_SHM_WIDTH as usize;
    const H: usize = DISPLAY_SHM_HEIGHT as usize;
    let x0 = x.min(W);
    let y0 = y.min(H);
    let x1 = x.saturating_add(rw).min(W);
    let y1 = y.saturating_add(rh).min(H);
    for row in y0..y1 {
        pixels[row * W + x0..row * W + x1].fill(col);
    }
}

#[inline]
fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - hx;
    let qy = (py - cy).abs() - hy;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    // Avoid `f32::hypot` (`hypotf@GLIBC_2.35` on Bookworm+): coordinates are bounded to 800x480
    // so `(ox*ox + oy*oy).sqrt()` lowers directly to ARMv7 VFPv3 `vsqrt.f32` with zero overflow.
    let out_dist = (ox * ox + oy * oy).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

fn fill_rounded_rect(
    pixels: &mut [u32],
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    radius: f32,
    col: u32,
) {
    fill_rounded_rect_i32(
        pixels, x as i32, y as i32, rw as i32, rh as i32, radius, col,
    );
}

#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect(
    pixels: &mut [u32],
    x: usize,
    y: usize,
    rw: usize,
    rh: usize,
    radius: f32,
    stroke_w: f32,
    col: u32,
) {
    stroke_rounded_rect_i32(
        pixels, x as i32, y as i32, rw as i32, rh as i32, radius, stroke_w, col,
    );
}

/// Perceptual volume bar fill (`docs/mazda-ux-invariants.md` §1): `norm.powf(0.68)`.
fn perceptual_volume_fill(volume: u8, max_volume: u8) -> f32 {
    let max_v = f32::from(max_volume.max(1));
    let norm = (f32::from(volume) / max_v).clamp(0.0, 1.0);
    if norm <= 0.0 {
        0.0
    } else if norm >= 1.0 {
        1.0
    } else {
        norm.powf(0.68)
    }
}

/// Inverse of `perceptual_volume_fill` so touch-dragging the Volume bar keeps the thumb
/// 1:1 glued directly under the finger across `0..=max_volume`.
fn volume_from_bar_frac(vis_frac: f32, max_volume: u8) -> u8 {
    let f = vis_frac.clamp(0.0, 1.0);
    if f <= 0.0 {
        return 0;
    }
    if f >= 1.0 {
        return max_volume;
    }
    let norm = f.powf(1.0 / 0.68).clamp(0.0, 1.0);
    (norm * f32::from(max_volume))
        .round()
        .clamp(0.0, f32::from(max_volume)) as u8
}

fn fill_rect_i32(pixels: &mut [u32], x: i32, y: i32, rw: i32, rh: i32, col: u32) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    if rw <= 0 || rh <= 0 {
        return;
    }
    let x0 = x.clamp(0, W);
    let y0 = y.clamp(0, H);
    let x1 = x.saturating_add(rw).clamp(0, W);
    let y1 = y.saturating_add(rh).clamp(0, H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    fill_rect(
        pixels,
        x0 as usize,
        y0 as usize,
        (x1 - x0) as usize,
        (y1 - y0) as usize,
        col,
    );
}

fn fill_rounded_rect_i32(
    pixels: &mut [u32],
    x: i32,
    y: i32,
    rw: i32,
    rh: i32,
    radius: f32,
    col: u32,
) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    if rw <= 0 || rh <= 0 {
        return;
    }
    let x0 = x.clamp(0, W);
    let y0 = y.clamp(0, H);
    let x1 = x.saturating_add(rw).clamp(0, W);
    let y1 = y.saturating_add(rh).clamp(0, H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = radius.min(rw as f32 * 0.5).min(rh as f32 * 0.5).max(0.0);
    if r <= 0.5 {
        fill_rect_i32(pixels, x, y, rw, rh, col);
        return;
    }
    let cx = x as f32 + rw as f32 * 0.5;
    let cy = y as f32 + rh as f32 * 0.5;
    let hx = rw as f32 * 0.5 - r;
    let hy = rh as f32 * 0.5 - r;
    let r_ceil = (r.ceil() as i32).saturating_add(1);
    let mid_y0 = (y + r_ceil).clamp(y0, y1);
    let mid_y1 = (y + rh - r_ceil).clamp(mid_y0, y1);
    let mid_x0 = (x + r_ceil).clamp(x0, x1);
    let mid_x1 = (x + rw - r_ceil).clamp(mid_x0, x1);

    for py in y0..y1 {
        let row_off = (py as usize) * (W as usize);
        if py >= mid_y0 && py < mid_y1 {
            pixels[row_off + x0 as usize..row_off + x1 as usize].fill(col);
            continue;
        }
        let fy = py as f32 + 0.5;
        if mid_x0 < mid_x1 {
            pixels[row_off + mid_x0 as usize..row_off + mid_x1 as usize].fill(col);
        }
        for px in x0..mid_x0 {
            let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov >= 1.0 {
                pixels[row_off + px as usize] = col;
            } else if cov > 0.0 {
                let a = (cov * 255.0 + 0.5) as u8;
                pixels[row_off + px as usize] = blend_xrgb(pixels[row_off + px as usize], col, a);
            }
        }
        for px in mid_x1..x1 {
            let d = rounded_rect_sdf(px as f32 + 0.5, fy, cx, cy, hx, hy, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov >= 1.0 {
                pixels[row_off + px as usize] = col;
            } else if cov > 0.0 {
                let a = (cov * 255.0 + 0.5) as u8;
                pixels[row_off + px as usize] = blend_xrgb(pixels[row_off + px as usize], col, a);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect_i32(
    pixels: &mut [u32],
    x: i32,
    y: i32,
    rw: i32,
    rh: i32,
    radius: f32,
    stroke_w: f32,
    col: u32,
) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    if rw <= 0 || rh <= 0 || stroke_w <= 0.0 {
        return;
    }
    let x0 = x.clamp(0, W);
    let y0 = y.clamp(0, H);
    let x1 = x.saturating_add(rw).clamp(0, W);
    let y1 = y.saturating_add(rh).clamp(0, H);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let r = radius.min(rw as f32 * 0.5).min(rh as f32 * 0.5).max(0.0);
    let cx = x as f32 + rw as f32 * 0.5;
    let cy = y as f32 + rh as f32 * 0.5;
    let hx = rw as f32 * 0.5 - r;
    let hy = rh as f32 * 0.5 - r;
    let band = (r.max(stroke_w).ceil() as i32).saturating_add(2);
    let edge = (stroke_w.ceil() as i32).saturating_add(2);

    let top_end = (y + band).clamp(y0, y1);
    let bot_start = (y + rh - band).clamp(top_end, y1);
    let left_end = (x + edge).clamp(x0, x1);
    let right_start = (x + rw - edge).clamp(left_end, x1);

    let mut plot = |px: i32, py: i32| {
        let d = rounded_rect_sdf(px as f32 + 0.5, py as f32 + 0.5, cx, cy, hx, hy, r);
        let outer = (0.5 - d).clamp(0.0, 1.0);
        let inner = (0.5 - (d + stroke_w)).clamp(0.0, 1.0);
        let cov = (outer - inner).clamp(0.0, 1.0);
        if cov > 0.0 {
            let idx = (py as usize) * (W as usize) + (px as usize);
            pixels[idx] = if cov >= 1.0 {
                col
            } else {
                blend_xrgb(pixels[idx], col, (cov * 255.0 + 0.5) as u8)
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

fn fill_circle_aa_i32(pixels: &mut [u32], cx: f32, cy: f32, radius: f32, col: u32) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    let x0 = ((cx - radius - 1.5).floor() as i32).clamp(0, W);
    let y0 = ((cy - radius - 1.5).floor() as i32).clamp(0, H);
    let x1 = ((cx + radius + 1.5).ceil() as i32).clamp(0, W);
    let y1 = ((cy + radius + 1.5).ceil() as i32).clamp(0, H);
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        let row_off = (py as usize) * (W as usize);
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            // Avoid `f32::hypot` (`hypotf@GLIBC_2.35` on Bookworm+).
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov >= 1.0 {
                pixels[row_off + px as usize] = col;
            } else if cov > 0.0 {
                pixels[row_off + px as usize] = blend_xrgb(
                    pixels[row_off + px as usize],
                    col,
                    (cov * 255.0 + 0.5) as u8,
                );
            }
        }
    }
}

fn stroke_circle_aa_i32(
    pixels: &mut [u32],
    cx: f32,
    cy: f32,
    radius: f32,
    stroke_w: f32,
    col: u32,
) {
    const W: i32 = DISPLAY_SHM_WIDTH as i32;
    const H: i32 = DISPLAY_SHM_HEIGHT as i32;
    let half_w = stroke_w * 0.5;
    let x0 = ((cx - radius - half_w - 1.5).floor() as i32).clamp(0, W);
    let y0 = ((cy - radius - half_w - 1.5).floor() as i32).clamp(0, H);
    let x1 = ((cx + radius + half_w + 1.5).ceil() as i32).clamp(0, W);
    let y1 = ((cy + radius + half_w + 1.5).ceil() as i32).clamp(0, H);
    for py in y0..y1 {
        let dy = py as f32 + 0.5 - cy;
        let row_off = (py as usize) * (W as usize);
        for px in x0..x1 {
            let dx = px as f32 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (half_w + 0.5 - (dist - radius).abs()).clamp(0.0, 1.0);
            if cov >= 1.0 {
                pixels[row_off + px as usize] = col;
            } else if cov > 0.0 {
                pixels[row_off + px as usize] = blend_xrgb(
                    pixels[row_off + px as usize],
                    col,
                    (cov * 255.0 + 0.5) as u8,
                );
            }
        }
    }
}

fn draw_text_i32(
    pixels: &mut [u32],
    x: i32,
    top_y: i32,
    max_x: i32,
    text: &str,
    style: TextStyle,
) -> f32 {
    FontEngine::global().draw_text_i32(pixels, x, top_y, 0, max_x, text, style)
}

fn draw_text_right_i32(
    pixels: &mut [u32],
    min_x: i32,
    right_x: i32,
    top_y: i32,
    text: &str,
    style: TextStyle,
) {
    let eng = FontEngine::global();
    let w = eng.measure_width(text, style.cap_px, style.weight).ceil() as i32;
    let x = (right_x - w).max(min_x);
    eng.draw_text_i32(pixels, x, top_y, 0, right_x, text, style);
}

fn draw_text_centered_i32(
    pixels: &mut [u32],
    rect: (i32, i32, i32, i32),
    text: &str,
    style: TextStyle,
) {
    let (box_x, box_y, box_w, box_h) = rect;
    let eng = FontEngine::global();
    let clamped_cap = style.cap_px.max(ISO15008_MIN_TEXT_PX as f32);
    let tw = eng.measure_width(text, clamped_cap, style.weight).round() as i32;
    let tx = box_x + (box_w - tw).max(0) / 2;
    let ty = box_y + (box_h - clamped_cap.round() as i32).max(0) / 2;
    eng.draw_text_i32(
        pixels,
        tx,
        ty,
        0,
        box_x + box_w,
        text,
        TextStyle {
            cap_px: clamped_cap,
            ..style
        },
    );
}

fn lerp_xrgb(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let alpha = (t * 255.0 + 0.5) as u8;
    blend_xrgb(a, b, alpha)
}

fn draw_text_clipped(
    pixels: &mut [u32],
    x: usize,
    top_y: usize,
    max_x: usize,
    text: &str,
    style: TextStyle,
) -> f32 {
    FontEngine::global().draw_text(pixels, x, top_y, max_x, text, style)
}

fn draw_text_centered(
    pixels: &mut [u32],
    rect: (usize, usize, usize, usize),
    text: &str,
    style: TextStyle,
) {
    let (bx, by, bw, bh) = rect;
    draw_text_centered_i32(
        pixels,
        (bx as i32, by as i32, bw as i32, bh as i32),
        text,
        style,
    );
}

#[derive(Clone, Copy)]
struct DashPalette {
    card: u32,
    track: u32,
    border: u32,
    divider: u32,
    accent: u32,
    fg: u32,
    muted: u32,
    night: bool,
    rev: bool,
}

fn render_page_media(
    pixels: &mut [u32],
    ox: i32,
    snap: &MzdStateShm,
    ui: &DashboardState,
    pal: DashPalette,
) {
    // Left Card: FM / AM Tuner & Vehicle Telemetry (x = 20..392, y = 76..376)
    fill_rounded_rect_i32(pixels, ox + 20, 76, 372, 300, 14.0, pal.card);
    stroke_rounded_rect_i32(pixels, ox + 20, 76, 372, 300, 14.0, 1.5, pal.border);

    draw_text_i32(
        pixels,
        ox + 40,
        94,
        ox + 372,
        "Tuner",
        TextStyle::regular(22.0, pal.muted),
    );

    let (freq_num, freq_unit) = match ui.band {
        RadioBand::Fm => (
            format!("{}.{}", ui.freq_khz / 1000, (ui.freq_khz % 1000) / 100),
            "MHz",
        ),
        RadioBand::Am => (format!("{}", ui.freq_khz), "kHz"),
    };
    let num_w = draw_text_i32(
        pixels,
        ox + 40,
        132,
        ox + 290,
        &freq_num,
        TextStyle::bold(50.0, pal.fg),
    );
    let unit_x = ox + 40 + num_w.round() as i32 + 10;
    draw_text_i32(
        pixels,
        unit_x,
        132 + 50 - 24,
        ox + 372,
        freq_unit,
        TextStyle::regular(24.0, pal.muted),
    );

    let band_line = if ui.station.is_empty() {
        match ui.band {
            RadioBand::Fm => "FM Stereo".to_string(),
            RadioBand::Am => "AM Mono".to_string(),
        }
    } else {
        format!(
            "{} · {}",
            match ui.band {
                RadioBand::Fm => "FM Stereo",
                RadioBand::Am => "AM Mono",
            },
            ui.station
        )
    };
    draw_text_i32(
        pixels,
        ox + 40,
        204,
        ox + 372,
        &band_line,
        TextStyle::bold(22.0, pal.accent),
    );

    fill_rect_i32(pixels, ox + 40, 246, 332, 1, pal.divider);

    draw_text_i32(
        pixels,
        ox + 40,
        262,
        ox + 200,
        "Reverse",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 200,
        ox + 372,
        262,
        if pal.rev { "Active" } else { "Off" },
        TextStyle::bold(22.0, if pal.rev { 0xF87171 } else { 0x6EE7B7 }),
    );

    let gear_str = match snap.gear {
        1 => "Park",
        2 => "Reverse",
        3 => "Neutral",
        4 => "Drive",
        5 => "Low",
        _ => "Unknown",
    };
    draw_text_i32(
        pixels,
        ox + 40,
        300,
        ox + 200,
        "Gear",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 200,
        ox + 372,
        300,
        gear_str,
        TextStyle::regular(22.0, pal.fg),
    );

    let speed_str = format!("{:.1} km/h", snap.speed_kph());
    draw_text_i32(
        pixels,
        ox + 40,
        338,
        ox + 180,
        "Speed",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 180,
        ox + 372,
        338,
        &speed_str,
        TextStyle::regular(22.0, pal.fg),
    );

    // Right Card: Touch-Draggable Audio Volume & Display Backlight (x = 408..780, y = 76..376)
    fill_rounded_rect_i32(pixels, ox + 408, 76, 372, 300, 14.0, pal.card);
    stroke_rounded_rect_i32(pixels, ox + 408, 76, 372, 300, 14.0, 1.5, pal.border);

    let is_muted = snap.has_flag(MzdFlags::MUTED);
    let shown_vol = ui.vol_drag_level.unwrap_or(snap.volume);
    draw_text_i32(
        pixels,
        ox + 428,
        94,
        ox + 560,
        "Volume",
        TextStyle::regular(22.0, pal.fg),
    );
    let vol_val = if is_muted {
        format!("Muted ({shown_vol})")
    } else {
        format!("{shown_vol}/{}", snap.max_volume)
    };
    draw_text_right_i32(
        pixels,
        ox + 540,
        ox + 760,
        94,
        &vol_val,
        TextStyle::bold(22.0, if is_muted { MUTED_SLATE_XRGB } else { pal.fg }),
    );

    // Directly touch-draggable Volume pill bar (x = 428..760, y = 128..152, 24 px height).
    let vol_frac = ui
        .vol_drag_frac
        .unwrap_or_else(|| perceptual_volume_fill(snap.volume, snap.max_volume))
        .clamp(0.0, 1.0);
    let vol_fill_col = if is_muted {
        MUTED_SLATE_XRGB
    } else {
        pal.accent
    };
    fill_rounded_rect_i32(
        pixels,
        ox + SLIDER_X,
        VOL_BAR_Y,
        SLIDER_W,
        SLIDER_H,
        12.0,
        pal.track,
    );
    let vol_fill_w = (vol_frac * SLIDER_W as f32).round() as i32;
    if vol_fill_w > 0 {
        fill_rounded_rect_i32(
            pixels,
            ox + SLIDER_X,
            VOL_BAR_Y,
            vol_fill_w.clamp(SLIDER_H, SLIDER_W),
            SLIDER_H,
            12.0,
            vol_fill_col,
        );
    }
    let vol_thumb_x =
        (ox + SLIDER_X) as f32 + (vol_frac * SLIDER_W as f32).clamp(12.0, (SLIDER_W - 12) as f32);
    let vol_thumb_y = VOL_BAR_Y as f32 + SLIDER_H as f32 * 0.5;
    let vol_dragging = ui.gesture == ActiveGesture::VolumeSlider;
    if vol_dragging {
        fill_circle_aa_i32(pixels, vol_thumb_x, vol_thumb_y, 17.5, vol_fill_col);
    }
    fill_circle_aa_i32(
        pixels,
        vol_thumb_x,
        vol_thumb_y,
        if vol_dragging { 14.0 } else { 12.5 },
        0xF8FAFC,
    );
    stroke_circle_aa_i32(
        pixels,
        vol_thumb_x,
        vol_thumb_y,
        if vol_dragging { 14.0 } else { 12.5 },
        1.5,
        vol_fill_col,
    );

    let shown_bl = ui.bl_drag_pct.unwrap_or(snap.backlight_pct);
    draw_text_i32(
        pixels,
        ox + 428,
        172,
        ox + 620,
        "Backlight",
        TextStyle::regular(22.0, pal.fg),
    );
    let bl_val = format!("{shown_bl}%");
    draw_text_right_i32(
        pixels,
        ox + 620,
        ox + 760,
        172,
        &bl_val,
        TextStyle::bold(22.0, pal.fg),
    );

    let bl_frac = ui
        .bl_drag_frac
        .unwrap_or_else(|| f32::from(snap.backlight_pct.min(100)) / 100.0)
        .clamp(0.0, 1.0);
    let bl_col = 0xF59E0B;
    fill_rounded_rect_i32(
        pixels,
        ox + SLIDER_X,
        BL_BAR_Y,
        SLIDER_W,
        SLIDER_H,
        12.0,
        pal.track,
    );
    let bl_w = (bl_frac * SLIDER_W as f32).round() as i32;
    if bl_w > 0 {
        fill_rounded_rect_i32(
            pixels,
            ox + SLIDER_X,
            BL_BAR_Y,
            bl_w.clamp(SLIDER_H, SLIDER_W),
            SLIDER_H,
            12.0,
            bl_col,
        );
    }
    let bl_thumb_x =
        (ox + SLIDER_X) as f32 + (bl_frac * SLIDER_W as f32).clamp(12.0, (SLIDER_W - 12) as f32);
    let bl_thumb_y = BL_BAR_Y as f32 + SLIDER_H as f32 * 0.5;
    let bl_dragging = ui.gesture == ActiveGesture::BacklightSlider;
    if bl_dragging {
        fill_circle_aa_i32(pixels, bl_thumb_x, bl_thumb_y, 17.5, bl_col);
    }
    fill_circle_aa_i32(
        pixels,
        bl_thumb_x,
        bl_thumb_y,
        if bl_dragging { 14.0 } else { 12.5 },
        0xF8FAFC,
    );
    stroke_circle_aa_i32(
        pixels,
        bl_thumb_x,
        bl_thumb_y,
        if bl_dragging { 14.0 } else { 12.5 },
        1.5,
        bl_col,
    );

    fill_rect_i32(pixels, ox + 428, 246, 332, 1, pal.divider);

    let amp_val = if snap.has_flag(MzdFlags::BOSE_AMP) {
        "Bose (0–63)"
    } else {
        "Std (0–100)"
    };
    draw_text_i32(
        pixels,
        ox + 428,
        262,
        ox + 540,
        "Amp",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 540,
        ox + 760,
        262,
        amp_val,
        TextStyle::regular(22.0, pal.fg),
    );

    let state_val = format!("#{}", snap.seq);
    draw_text_i32(
        pixels,
        ox + 428,
        300,
        ox + 540,
        "State",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 540,
        ox + 760,
        300,
        &state_val,
        TextStyle::regular(22.0, pal.fg),
    );

    let frame_val = format!("#{}", ui.frame_count);
    draw_text_i32(
        pixels,
        ox + 428,
        338,
        ox + 540,
        "Frame",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 540,
        ox + 760,
        338,
        &frame_val,
        TextStyle::regular(22.0, pal.fg),
    );
}

fn render_page_vehicle(pixels: &mut [u32], ox: i32, snap: &MzdStateShm, pal: DashPalette) {
    // Left Card: Speed & Powertrain (x = 20..392, y = 76..376)
    fill_rounded_rect_i32(pixels, ox + 20, 76, 372, 300, 14.0, pal.card);
    stroke_rounded_rect_i32(pixels, ox + 20, 76, 372, 300, 14.0, 1.5, pal.border);

    draw_text_i32(
        pixels,
        ox + 40,
        94,
        ox + 372,
        "Vehicle Telemetry",
        TextStyle::regular(22.0, pal.muted),
    );

    let speed_num = format!("{:.1}", snap.speed_kph());
    let num_w = draw_text_i32(
        pixels,
        ox + 40,
        132,
        ox + 280,
        &speed_num,
        TextStyle::bold(50.0, pal.fg),
    );
    draw_text_i32(
        pixels,
        ox + 40 + num_w.round() as i32 + 10,
        132 + 50 - 24,
        ox + 372,
        "km/h",
        TextStyle::regular(24.0, pal.muted),
    );

    let gear_str = match snap.gear {
        1 => "Park",
        2 => "Reverse",
        3 => "Neutral",
        4 => "Drive",
        5 => "Low",
        _ => "Unknown",
    };
    let mode_line = format!(
        "{gear_str} · {}",
        if snap.is_acc_on() {
            "ACC On"
        } else {
            "Standby"
        }
    );
    draw_text_i32(
        pixels,
        ox + 40,
        204,
        ox + 372,
        &mode_line,
        TextStyle::bold(22.0, if snap.is_acc_on() { 0x6EE7B7 } else { 0xF59E0B }),
    );

    fill_rect_i32(pixels, ox + 40, 246, 332, 1, pal.divider);

    draw_text_i32(
        pixels,
        ox + 40,
        262,
        ox + 210,
        "Gear",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 210,
        ox + 372,
        262,
        gear_str,
        TextStyle::bold(22.0, pal.fg),
    );

    draw_text_i32(
        pixels,
        ox + 40,
        300,
        ox + 210,
        "Ignition",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 210,
        ox + 372,
        300,
        if snap.is_acc_on() { "Run" } else { "Off" },
        TextStyle::regular(22.0, pal.fg),
    );

    draw_text_i32(
        pixels,
        ox + 40,
        338,
        ox + 210,
        "Parking",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 210,
        ox + 372,
        338,
        if snap.has_flag(MzdFlags::PARKING_BRAKE) {
            "Engaged"
        } else {
            "Released"
        },
        TextStyle::regular(22.0, pal.fg),
    );

    // Right Card: Live Center-Zero Steering Gauge & Chassis (x = 408..780, y = 76..376)
    fill_rounded_rect_i32(pixels, ox + 408, 76, 372, 300, 14.0, pal.card);
    stroke_rounded_rect_i32(pixels, ox + 408, 76, 372, 300, 14.0, 1.5, pal.border);

    let steer_deg = (f32::from(snap.steering_deg_x10) * 0.1)
        .round()
        .clamp(-45.0, 45.0) as i32;
    let steer_txt = if steer_deg == 0 {
        "0°".to_string()
    } else {
        format!("{steer_deg:+}°")
    };
    draw_text_i32(
        pixels,
        ox + 428,
        94,
        ox + 600,
        "Steering",
        TextStyle::regular(22.0, pal.fg),
    );
    draw_text_right_i32(
        pixels,
        ox + 600,
        ox + 760,
        94,
        &steer_txt,
        TextStyle::bold(22.0, if steer_deg == 0 { pal.fg } else { pal.accent }),
    );

    // Center-zero steering angle gauge (x = 428..760, y = 132..156)
    fill_rounded_rect_i32(pixels, ox + 428, 132, 332, 24, 12.0, pal.track);
    let mid_x = ox + 428 + 166;
    let steer_norm = (f32::from(snap.steering_deg_x10) / 450.0).clamp(-1.0, 1.0);
    let bar_dx = (steer_norm * 154.0).round() as i32;
    if bar_dx > 0 {
        fill_rounded_rect_i32(pixels, mid_x, 132, bar_dx.max(12), 24, 10.0, pal.accent);
    } else if bar_dx < 0 {
        let w = (-bar_dx).max(12);
        fill_rounded_rect_i32(pixels, mid_x - w, 132, w, 24, 10.0, pal.accent);
    }
    fill_rect_i32(pixels, mid_x - 1, 128, 3, 32, pal.muted);
    fill_circle_aa_i32(pixels, (mid_x + bar_dx) as f32, 144.0, 12.0, 0xF8FAFC);

    draw_text_i32(
        pixels,
        ox + 428,
        168,
        ox + 510,
        "-45°",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_centered_i32(
        pixels,
        (ox + 550, 168, 88, 24),
        "0°",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 670,
        ox + 760,
        168,
        "+45°",
        TextStyle::regular(22.0, pal.muted),
    );

    fill_rect_i32(pixels, ox + 428, 212, 332, 1, pal.divider);

    let batt_str = format!("{:.1} V", f32::from(snap.battery_mv) / 1000.0);
    draw_text_i32(
        pixels,
        ox + 428,
        230,
        ox + 570,
        "Battery",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 570,
        ox + 760,
        230,
        &batt_str,
        TextStyle::regular(22.0, pal.fg),
    );

    let cam_str = match CameraSignalState::from(snap.camera_sig_state) {
        CameraSignalState::Locked => "Locked",
        CameraSignalState::NoSignal => "No Signal",
        _ => "Auto",
    };
    draw_text_i32(
        pixels,
        ox + 428,
        274,
        ox + 570,
        "Camera",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 570,
        ox + 760,
        274,
        cam_str,
        TextStyle::regular(22.0, pal.fg),
    );

    let illum_str = format!(
        "{} · {}%",
        if pal.night { "Night" } else { "Day" },
        snap.backlight_pct
    );
    draw_text_i32(
        pixels,
        ox + 428,
        318,
        ox + 560,
        "Display",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 560,
        ox + 760,
        318,
        &illum_str,
        TextStyle::regular(22.0, pal.fg),
    );
}

fn format_stage_axis(val: f32, neg_ch: char, pos_ch: char) -> String {
    let steps = (val * 9.0).round().clamp(-9.0, 9.0) as i32;
    if steps == 0 {
        "Center".to_string()
    } else if steps < 0 {
        format!("{neg_ch}{}", -steps)
    } else {
        format!("{pos_ch}{steps}")
    }
}

fn render_page_sound_stage(
    pixels: &mut [u32],
    ox: i32,
    snap: &MzdStateShm,
    ui: &DashboardState,
    pal: DashPalette,
) {
    // Left Card: Interactive 2D Draggable Bose Cabin Sound Stage (x = 20..464, y = 76..376)
    fill_rounded_rect_i32(pixels, ox + 20, 76, 444, 300, 14.0, pal.card);
    stroke_rounded_rect_i32(pixels, ox + 20, 76, 444, 300, 14.0, 1.5, pal.border);

    let pad_x = ox + STAGE_PAD_X;
    let pad_y = STAGE_PAD_Y;
    fill_rounded_rect_i32(
        pixels,
        pad_x,
        pad_y,
        STAGE_PAD_W,
        STAGE_PAD_H,
        12.0,
        pal.track,
    );
    stroke_rounded_rect_i32(
        pixels,
        pad_x,
        pad_y,
        STAGE_PAD_W,
        STAGE_PAD_H,
        12.0,
        1.5,
        if ui.gesture == ActiveGesture::StagePad {
            pal.accent
        } else {
            pal.divider
        },
    );

    let cx = (pad_x + STAGE_PAD_W / 2) as f32;
    let cy = (pad_y + STAGE_PAD_H / 2) as f32;
    // Cabin stage crosshairs & concentric acoustic rings
    fill_rect_i32(
        pixels,
        pad_x + 16,
        pad_y + STAGE_PAD_H / 2,
        STAGE_PAD_W - 32,
        1,
        pal.divider,
    );
    fill_rect_i32(
        pixels,
        pad_x + STAGE_PAD_W / 2,
        pad_y + 16,
        1,
        STAGE_PAD_H - 32,
        pal.divider,
    );
    stroke_circle_aa_i32(pixels, cx, cy, 46.0, 1.5, pal.divider);
    stroke_circle_aa_i32(pixels, cx, cy, 92.0, 1.5, pal.divider);

    // Axis markers (ISO 15008 >= 22 px)
    draw_text_centered_i32(
        pixels,
        (pad_x + STAGE_PAD_W / 2 - 20, pad_y + 6, 40, 24),
        "F",
        TextStyle::bold(22.0, pal.muted),
    );
    draw_text_centered_i32(
        pixels,
        (
            pad_x + STAGE_PAD_W / 2 - 20,
            pad_y + STAGE_PAD_H - 30,
            40,
            24,
        ),
        "R",
        TextStyle::bold(22.0, pal.muted),
    );
    draw_text_i32(
        pixels,
        pad_x + 12,
        pad_y + STAGE_PAD_H / 2 - 11,
        pad_x + 48,
        "L",
        TextStyle::bold(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        pad_x + STAGE_PAD_W - 48,
        pad_x + STAGE_PAD_W - 12,
        pad_y + STAGE_PAD_H / 2 - 11,
        "R",
        TextStyle::bold(22.0, pal.muted),
    );

    // Smooth 1:1 draggable acoustic focus puck
    let puck_x = cx + ui.stage_x.clamp(-1.0, 1.0) * 164.0;
    let puck_y = cy + ui.stage_y.clamp(-1.0, 1.0) * 94.0;
    let pad_drag = ui.gesture == ActiveGesture::StagePad;
    if pad_drag {
        stroke_circle_aa_i32(pixels, puck_x, puck_y, 26.0, 2.0, pal.accent);
    }
    fill_circle_aa_i32(
        pixels,
        puck_x,
        puck_y,
        if pad_drag { 20.0 } else { 17.5 },
        pal.accent,
    );
    fill_circle_aa_i32(pixels, puck_x, puck_y, 6.5, 0xF8FAFC);

    // Right Card: Live Balance/Fader Readout & Spring-Center Action (x = 480..780, y = 76..376)
    fill_rounded_rect_i32(pixels, ox + 480, 76, 300, 300, 14.0, pal.card);
    stroke_rounded_rect_i32(pixels, ox + 480, 76, 300, 300, 14.0, 1.5, pal.border);

    draw_text_i32(
        pixels,
        ox + 504,
        94,
        ox + 756,
        "Sound Stage",
        TextStyle::bold(22.0, pal.fg),
    );
    fill_rect_i32(pixels, ox + 504, 130, 252, 1, pal.divider);

    let bal_str = format_stage_axis(ui.stage_x, 'L', 'R');
    draw_text_i32(
        pixels,
        ox + 504,
        148,
        ox + 630,
        "Balance",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 630,
        ox + 756,
        148,
        &bal_str,
        TextStyle::bold(22.0, pal.fg),
    );

    let fad_str = format_stage_axis(-ui.stage_y, 'R', 'F');
    draw_text_i32(
        pixels,
        ox + 504,
        192,
        ox + 630,
        "Fader",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 630,
        ox + 756,
        192,
        &fad_str,
        TextStyle::bold(22.0, pal.fg),
    );

    let amp_str = if snap.has_flag(MzdFlags::BOSE_AMP) {
        "Bose"
    } else {
        "Standard"
    };
    draw_text_i32(
        pixels,
        ox + 504,
        236,
        ox + 630,
        "System",
        TextStyle::regular(22.0, pal.muted),
    );
    draw_text_right_i32(
        pixels,
        ox + 630,
        ox + 756,
        236,
        amp_str,
        TextStyle::regular(22.0, pal.fg),
    );

    let centered = ui.stage_x.abs() < 0.02 && ui.stage_y.abs() < 0.02;
    let btn_bg = if centered {
        if pal.night {
            0x1A2638
        } else {
            0x1F324D
        }
    } else {
        0x1D4ED8
    };
    fill_rounded_rect_i32(
        pixels,
        ox + STAGE_CENTER_BTN_X,
        STAGE_CENTER_BTN_Y,
        STAGE_CENTER_BTN_W,
        STAGE_CENTER_BTN_H,
        12.0,
        btn_bg,
    );
    draw_text_centered_i32(
        pixels,
        (
            ox + STAGE_CENTER_BTN_X,
            STAGE_CENTER_BTN_Y,
            STAGE_CENTER_BTN_W,
            STAGE_CENTER_BTN_H,
        ),
        "Center Stage",
        TextStyle::bold(22.0, if centered { pal.muted } else { pal.fg }),
    );
}

fn render_dashboard_pixels(pixels: &mut [u32], snap: &MzdStateShm, ui: &mut DashboardState) {
    const W: usize = DISPLAY_SHM_WIDTH as usize;
    let night = snap.is_night_mode();
    let rev = snap.is_reverse();

    // Semantic palette per `docs/mazda-ux-invariants.md` §§4-5:
    // - Dark obsidian ground with >= 0.62 Night / >= 0.72 Day off-axis TN-LVDS text contrast.
    // - Sapphire for interactive/focus states; Red reserved strictly for faults & Reverse interlock.
    // - Muted volume bar uses Quiescent Neutral Slate (0x94A3B8), never red.
    let bg = if night { 0x05080F } else { 0x0B1220 };
    let bar = if night { 0x0C1320 } else { 0x131E32 };
    let pal = DashPalette {
        card: if night { 0x0F1726 } else { 0x152238 },
        track: if night { 0x070B13 } else { 0x0A111F },
        border: if rev {
            0xDC2626
        } else if night {
            0x223854
        } else {
            0x2A476E
        },
        divider: if night { 0x1B2B42 } else { 0x223858 },
        accent: if night { 0x7DD3FC } else { 0x58A6FF },
        fg: 0xF3F6FA,
        muted: if night { 0xA6B8CE } else { 0xB8C8DC },
        night,
        rev,
    };

    ui.frame_count = ui.frame_count.wrapping_add(1);

    pixels.fill(bg);
    fill_rect(pixels, 0, 0, W, 62, bar);
    fill_rect(pixels, 0, 62, W, 2, pal.border);

    // Top status bar: smooth anti-aliased Inter Bold/Regular (>= 22 px ISO 15008 cap-height floor).
    draw_text_clipped(
        pixels,
        20,
        20,
        212,
        "Hello CMU",
        TextStyle::bold(22.0, pal.fg),
    );

    let secs = ui.started.elapsed().as_secs();
    let clock = format!("{:02}:{:02}", (secs / 60) % 100, secs % 60);
    draw_text_clipped(
        pixels,
        218,
        20,
        336,
        &clock,
        TextStyle::bold(22.0, pal.accent),
    );

    let batt = format!("{:.1} V", f32::from(snap.battery_mv) / 1000.0);
    draw_text_clipped(
        pixels,
        348,
        20,
        480,
        &batt,
        TextStyle::regular(22.0, pal.fg),
    );

    let mode_bg = if night { 0x253352 } else { 0x1D4472 };
    fill_rounded_rect(pixels, 494, 11, 134, 40, 10.0, mode_bg);
    draw_text_centered(
        pixels,
        (494, 11, 134, 40),
        if night { "Night" } else { "Day" },
        TextStyle::bold(22.0, pal.fg),
    );

    let rev_pill_bg = if rev { 0xDC2626 } else { 0x166534 };
    fill_rounded_rect(pixels, 642, 11, 138, 40, 10.0, rev_pill_bg);
    draw_text_centered(
        pixels,
        (642, 11, 138, 40),
        if rev { "Reverse" } else { "Safe" },
        TextStyle::bold(22.0, pal.fg),
    );

    // Horizontal 3-page swipeable carousel (only draws pages intersecting 0..800 px).
    let scroll_px = (ui.carousel_pos * W as f32).round() as i32;
    let ox0 = -scroll_px;
    if ox0 + W as i32 > 0 && ox0 < W as i32 {
        render_page_media(pixels, ox0, snap, ui, pal);
    }
    let ox1 = W as i32 - scroll_px;
    if ox1 + W as i32 > 0 && ox1 < W as i32 {
        render_page_vehicle(pixels, ox1, snap, pal);
    }
    let ox2 = (W as i32) * 2 - scroll_px;
    if ox2 + W as i32 > 0 && ox2 < W as i32 {
        render_page_sound_stage(pixels, ox2, snap, ui, pal);
    }

    // Smoothly interpolated 3-page indicator dots/pills (y = 385..393)
    let mut dot_widths = [0i32; CAROUSEL_PAGES];
    let mut dot_weights = [0.0f32; CAROUSEL_PAGES];
    let mut total_dots_w = 0i32;
    let gap = 10i32;
    for p in 0..CAROUSEL_PAGES {
        let weight = (1.0 - (ui.carousel_pos - p as f32).abs()).clamp(0.0, 1.0);
        dot_weights[p] = weight;
        dot_widths[p] = (8.0 + weight * 22.0).round() as i32;
        total_dots_w += dot_widths[p];
    }
    total_dots_w += gap * (CAROUSEL_PAGES as i32 - 1);
    let mut dot_x = (W as i32 - total_dots_w) / 2;
    let dot_inactive = if night { 0x263A54 } else { 0x334E73 };
    for p in 0..CAROUSEL_PAGES {
        let col = lerp_xrgb(dot_inactive, pal.accent, dot_weights[p]);
        fill_rounded_rect_i32(pixels, dot_x, 385, dot_widths[p], 8, 4.0, col);
        dot_x += dot_widths[p] + gap;
    }

    // Bottom Input Activity Banner (x = 20..780, y = 402..466, 14 px rounded card)
    fill_rounded_rect(pixels, 20, 402, 760, 64, 14.0, pal.card);
    stroke_rounded_rect(pixels, 20, 402, 760, 64, 14.0, 1.5, pal.border);
    draw_text_clipped(
        pixels,
        40,
        423,
        130,
        "Input",
        TextStyle::bold(22.0, pal.muted),
    );
    draw_text_clipped(
        pixels,
        134,
        423,
        760,
        &ui.last_input,
        TextStyle::regular(22.0, pal.fg),
    );
}

/// Send a HAL command (`want_ack = true`) and wait for the matching `Ack` within `timeout`,
/// logging any interleaved events (such as the initial connect burst).
fn send_cmd_checked(
    hal: &mut HalClient,
    next_id: &mut u32,
    cmd: HalCommand,
    timeout: Duration,
    ui: &mut DashboardState,
) -> Result<AckStatus, String> {
    let id = *next_id;
    *next_id = next_id.wrapping_add(1).max(1);
    hal.send_cmd(id, true, cmd)
        .map_err(|e| format!("send_cmd failed: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        while let Some(frame) = hal
            .try_recv()
            .map_err(|e| format!("hal recv failed: {e}"))?
        {
            match frame {
                HalFrame::Ack { id: ack_id, ack } if ack_id == id => return Ok(ack.status),
                HalFrame::Hello(h) => {
                    println!(
                        "[hello-cmu] hal hello: board={} {}x{} max_vol={}",
                        h.board_id, h.display[0], h.display[1], h.max_volume
                    );
                }
                HalFrame::Event(HalEvent::Tuner {
                    band,
                    freq_khz,
                    station,
                    ..
                }) => {
                    ui.band = band;
                    ui.freq_khz = freq_khz;
                    ui.station = station.unwrap_or_default();
                }
                HalFrame::Event(ev) => {
                    println!("[hello-cmu] hal event: {ev:?}");
                }
                _ => {}
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("timed out waiting for HAL ack id={id}"));
        }
        let mut pfd = libc::pollfd {
            fd: hal.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rem_ms = (deadline - now).as_millis().min(100) as libc::c_int;
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll failed: {}", io::Error::last_os_error()));
        }
    }
}

/// Pure gesture handler separated from socket I/O so slider drag, carousel swipe, spring settle,
/// and 2D stage pad behavior are directly unit-testable without mocks.
fn apply_touch_event(
    ev: &MzdInputEvent,
    snap: &MzdStateShm,
    brightness: &mut u8,
    ui: &mut DashboardState,
    now: Instant,
) -> Option<HalCommand> {
    let phase = InputPhase::try_from(ev.phase).ok()?;
    let x = i32::from(ev.x);
    let y = i32::from(ev.y);
    let max_vol = snap.max_volume.max(1);

    let update_volume_drag = |ui: &mut DashboardState, px: i32| -> Option<HalCommand> {
        let frac = ((px - SLIDER_X) as f32 / SLIDER_W as f32).clamp(0.0, 1.0);
        let level = volume_from_bar_frac(frac, max_vol);
        let prev = ui.vol_drag_level;
        ui.vol_drag_frac = Some(frac);
        ui.vol_drag_level = Some(level);
        ui.last_input = format!("Volume {level}/{max_vol}");
        if prev != Some(level) {
            Some(HalCommand::SetVolume {
                level,
                stream: Some(AudioStream::Media),
            })
        } else {
            None
        }
    };

    let update_backlight_drag =
        |ui: &mut DashboardState, brightness: &mut u8, px: i32| -> Option<HalCommand> {
            let frac = ((px - SLIDER_X) as f32 / SLIDER_W as f32).clamp(0.0, 1.0);
            let percent = (frac * 100.0).round().clamp(10.0, 100.0) as u8;
            let prev = ui.bl_drag_pct;
            ui.bl_drag_frac = Some(frac);
            ui.bl_drag_pct = Some(percent);
            *brightness = percent;
            ui.last_input = format!("Backlight {percent}%");
            if prev != Some(percent) {
                Some(HalCommand::SetBrightness { percent })
            } else {
                None
            }
        };

    let update_stage_drag = |ui: &mut DashboardState, px: i32, py: i32| {
        let cx = (STAGE_PAD_X + STAGE_PAD_W / 2) as f32;
        let cy = (STAGE_PAD_Y + STAGE_PAD_H / 2) as f32;
        ui.stage_x = ((px as f32 - cx) / 164.0).clamp(-1.0, 1.0);
        ui.stage_y = ((py as f32 - cy) / 94.0).clamp(-1.0, 1.0);
        ui.stage_vx = 0.0;
        ui.stage_vy = 0.0;
        ui.stage_centering = false;
        let bal = format_stage_axis(ui.stage_x, 'L', 'R');
        let fad = format_stage_axis(-ui.stage_y, 'R', 'F');
        ui.last_input = format!("Stage {bal} · {fad}");
    };

    match phase {
        InputPhase::Down => {
            // 1. Direct Volume / Backlight slider hit-boxes on Page 0 (52 px tall touch targets).
            if ui.carousel_pos.abs() < 0.15 {
                if (SLIDER_X - 12..=SLIDER_X + SLIDER_W + 12).contains(&x)
                    && (VOL_BAR_Y - 14..=VOL_BAR_Y + SLIDER_H + 14).contains(&y)
                {
                    ui.gesture = ActiveGesture::VolumeSlider;
                    ui.vol_drag_level = None;
                    return update_volume_drag(ui, x);
                }
                if (SLIDER_X - 12..=SLIDER_X + SLIDER_W + 12).contains(&x)
                    && (BL_BAR_Y - 14..=BL_BAR_Y + SLIDER_H + 14).contains(&y)
                {
                    ui.gesture = ActiveGesture::BacklightSlider;
                    ui.bl_drag_pct = None;
                    return update_backlight_drag(ui, brightness, x);
                }
            }

            // 2. Interactive Bose Balance/Fader 2D pad & Center button on Page 2.
            if (ui.carousel_pos - 2.0).abs() < 0.15 {
                if (STAGE_PAD_X..=STAGE_PAD_X + STAGE_PAD_W).contains(&x)
                    && (STAGE_PAD_Y..=STAGE_PAD_Y + STAGE_PAD_H).contains(&y)
                {
                    ui.gesture = ActiveGesture::StagePad;
                    update_stage_drag(ui, x, y);
                    return None;
                }
                if (STAGE_CENTER_BTN_X..=STAGE_CENTER_BTN_X + STAGE_CENTER_BTN_W).contains(&x)
                    && (STAGE_CENTER_BTN_Y..=STAGE_CENTER_BTN_Y + STAGE_CENTER_BTN_H).contains(&y)
                {
                    ui.stage_centering = true;
                    ui.last_anim_at = now;
                    ui.last_input = "Stage Centered".to_string();
                    return None;
                }
            }

            // 3. Page indicator strip tap or carousel swipe gesture (y = 74..398).
            if (CAROUSEL_TOP_Y..=CAROUSEL_BOT_Y + 20).contains(&y) {
                ui.gesture = ActiveGesture::CarouselSwipe;
                ui.drag_start_x = ev.x;
                ui.drag_start_pos = ui.carousel_pos;
                ui.drag_start_page =
                    ui.carousel_pos
                        .round()
                        .clamp(0.0, (CAROUSEL_PAGES - 1) as f32) as usize;
                ui.last_drag_x = ev.x;
                ui.last_drag_at = now;
                ui.swipe_vel = 0.0;
                ui.carousel_vel = 0.0;
            }
            ui.last_input = format!("Touch ({}, {}) · phase {}", ev.x, ev.y, ev.phase);
            None
        }
        InputPhase::Move => match ui.gesture {
            ActiveGesture::VolumeSlider => update_volume_drag(ui, x),
            ActiveGesture::BacklightSlider => update_backlight_drag(ui, brightness, x),
            ActiveGesture::StagePad => {
                update_stage_drag(ui, x, y);
                None
            }
            ActiveGesture::CarouselSwipe => {
                let dx = (i32::from(ev.x) - i32::from(ui.drag_start_x)) as f32;
                let raw = ui.drag_start_pos - dx / (DISPLAY_SHM_WIDTH as f32);
                let max_p = (CAROUSEL_PAGES - 1) as f32;
                ui.carousel_pos = if raw < 0.0 {
                    raw * 0.28
                } else if raw > max_p {
                    max_p + (raw - max_p) * 0.28
                } else {
                    raw
                };
                let dt = now
                    .saturating_duration_since(ui.last_drag_at)
                    .as_secs_f32()
                    .max(0.004);
                let inst_vel = -((i32::from(ev.x) - i32::from(ui.last_drag_x)) as f32)
                    / (DISPLAY_SHM_WIDTH as f32)
                    / dt;
                ui.swipe_vel = ui.swipe_vel * 0.45 + inst_vel * 0.55;
                ui.last_drag_x = ev.x;
                ui.last_drag_at = now;
                let nearest = ui.carousel_pos.round().clamp(0.0, max_p) as usize + 1;
                ui.last_input = format!("Swipe · Page {nearest}/{CAROUSEL_PAGES}");
                None
            }
            ActiveGesture::None => None,
        },
        InputPhase::Up => {
            let ended = ui.gesture;
            ui.gesture = ActiveGesture::None;
            match ended {
                ActiveGesture::VolumeSlider => {
                    ui.vol_drag_frac = None;
                    ui.vol_drag_level = None;
                }
                ActiveGesture::BacklightSlider => {
                    ui.bl_drag_frac = None;
                    ui.bl_drag_pct = None;
                }
                ActiveGesture::CarouselSwipe => {
                    let max_idx = CAROUSEL_PAGES - 1;
                    let moved_px = (i32::from(ev.x) - i32::from(ui.drag_start_x)).abs();
                    let next_page = if moved_px < 12 && (376..=404).contains(&y) {
                        // Tap on the page indicator strip jumps directly to the tapped page dot.
                        if x < 386 {
                            0
                        } else if x <= 414 {
                            1
                        } else {
                            2
                        }
                    } else if ui.swipe_vel > 0.55 {
                        (ui.drag_start_page + 1).min(max_idx)
                    } else if ui.swipe_vel < -0.55 {
                        ui.drag_start_page.saturating_sub(1)
                    } else {
                        ui.carousel_pos.round().clamp(0.0, max_idx as f32) as usize
                    };
                    ui.carousel_vel = if moved_px < 12 {
                        0.0
                    } else {
                        ui.swipe_vel.clamp(-6.0, 6.0)
                    };
                    ui.set_target_page(next_page, now);
                    let page_name = match next_page {
                        0 => "Media & Controls",
                        1 => "Vehicle Telemetry",
                        _ => "Sound Stage",
                    };
                    ui.last_input =
                        format!("Page {}/{CAROUSEL_PAGES} · {page_name}", next_page + 1);
                }
                ActiveGesture::StagePad | ActiveGesture::None => {}
            }
            None
        }
        InputPhase::Cancel => {
            let ended = ui.gesture;
            ui.gesture = ActiveGesture::None;
            ui.vol_drag_frac = None;
            ui.vol_drag_level = None;
            ui.bl_drag_frac = None;
            ui.bl_drag_pct = None;
            if ended == ActiveGesture::CarouselSwipe {
                ui.carousel_vel = 0.0;
                ui.set_target_page(ui.drag_start_page, now);
            }
            None
        }
    }
}

/// Handle a 16-byte binary input event from `/run/mzd/input.sock`.
fn handle_input(
    ev: &MzdInputEvent,
    snap: &MzdStateShm,
    brightness: &mut u8,
    hal: &HalClient,
    next_id: &mut u32,
    ui: &mut DashboardState,
    now: Instant,
) {
    let reverse_active = snap.is_reverse();
    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) => match RotaryId::try_from(ev.code) {
            Ok(RotaryId::Volume) => {
                // Layer 1 consumes hardware volume controls below the API (state.shm + EvtVolumeUi).
            }
            Ok(RotaryId::Commander) => {
                if !reverse_active {
                    let next = (i32::from(*brightness) + i32::from(ev.x) * 5).clamp(10, 100) as u8;
                    if next != *brightness {
                        *brightness = next;
                        let id = *next_id;
                        *next_id = next_id.wrapping_add(1).max(1);
                        let _ =
                            hal.send_cmd(id, false, HalCommand::SetBrightness { percent: next });
                    }
                }
                ui.last_input = format!("Commander {:+} · Backlight {}%", ev.x, *brightness);
                println!(
                    "[hello-cmu] commander dial delta={:+} -> brightness={}%",
                    ev.x, *brightness
                );
            }
            Err(_) => {}
        },
        Ok(InputKind::Button) => {
            if let Ok(key) = CarKey::try_from(ev.code) {
                let pressed = ev.phase == InputPhase::Down as u8;
                if pressed {
                    match key {
                        CarKey::CommanderRight => {
                            let next = (ui.target_page + 1).min(CAROUSEL_PAGES - 1);
                            ui.set_target_page(next, now);
                            ui.last_input =
                                format!("Commander Right · Page {}/{CAROUSEL_PAGES}", next + 1);
                        }
                        CarKey::CommanderLeft => {
                            let next = ui.target_page.saturating_sub(1);
                            ui.set_target_page(next, now);
                            ui.last_input =
                                format!("Commander Left · Page {}/{CAROUSEL_PAGES}", next + 1);
                        }
                        CarKey::Home => {
                            ui.set_target_page(0, now);
                            ui.last_input = "Home · Page 1/3".to_string();
                        }
                        _ => {
                            ui.last_input = format!("Button {key:?}");
                        }
                    }
                }
                println!("[hello-cmu] button {key:?} pressed={pressed}");
            }
        }
        Ok(InputKind::Touch) => {
            if let Some(cmd) = apply_touch_event(ev, snap, brightness, ui, now) {
                if !reverse_active {
                    let id = *next_id;
                    *next_id = next_id.wrapping_add(1).max(1);
                    let _ = hal.send_cmd(id, false, cmd);
                }
            }
            if ev.phase != InputPhase::Move as u8 {
                println!(
                    "[hello-cmu] touch slot={} phase={} ({}, {})",
                    ev.code, ev.phase, ev.x, ev.y
                );
            }
        }
        Err(_) => {}
    }
}

/// Run the Guest event loop. Returns after clean shutdown or when `max_input_events` are handled.
fn run_guest(run_dir: &Path, max_input_events: Option<usize>) -> Result<(), String> {
    run_guest_with_display(run_dir, None, true, max_input_events)
}

fn run_guest_with_display(
    run_dir: &Path,
    explicit_display: Option<GuestDisplay>,
    auto_open_display: bool,
    max_input_events: Option<usize>,
) -> Result<(), String> {
    // 1. Open 64-byte state.shm for < 50 ns lock-free Reverse & vehicle polling.
    let shm = StateShmReader::open(&endpoint_path(run_dir, STATE_SHM_FILE))
        .map_err(|e| format!("open state.shm failed: {e}"))?;
    let snap = shm
        .try_read()
        .ok_or_else(|| "state.shm header invalid or uninitialized".to_string())?;
    let mut last_reverse = snap.is_reverse();
    let mut brightness = if snap.backlight_pct > 0 {
        snap.backlight_pct
    } else {
        70
    };
    println!(
        "[hello-cmu] state.shm seq={} reverse={} backlight={}% vol={}/{}",
        snap.seq, last_reverse, snap.backlight_pct, snap.volume, snap.max_volume
    );

    // 2. Connect to 16-byte binary input.sock and binary C-ABI + TLV hal.sock.
    let mut input = InputClient::connect(&endpoint_path(run_dir, INPUT_SOCK_FILE))
        .map_err(|e| format!("connect input.sock failed: {e}"))?;
    let mut hal = HalClient::connect(&endpoint_path(run_dir, HAL_SOCK_FILE))
        .map_err(|e| format!("connect hal.sock failed: {e}"))?;
    hal.set_nonblocking(true)
        .map_err(|e| format!("hal nonblocking failed: {e}"))?;

    // 3. Configure initial brightness/volume, open unified `mzd_display::Display`, render Frame 0,
    //    and announce GuestReady (`caps = 0`, fail-safe default; `mzdd` atomically writes
    //    `/run/mzd/healthy` and keeps `/run/mzd` read-only to Guests).
    let mut ui = DashboardState::default();
    let mut next_id: u32 = 1;
    let ack_timeout = Duration::from_secs(2);
    let mut drm_yield = DrmYieldState::Holding;
    if snap.is_drm_failover() {
        if snap.is_reverse() {
            // Cold-booted directly into active Reverse failover: let mzdd keep DRM master until
            // Reverse exits, then claim and open/reclaim Display cleanly.
            drm_yield = DrmYieldState::Yielded {
                reason: DrmYieldReason::Reverse,
                acked_at: Instant::now(),
                saw_failover: true,
            };
        } else {
            let _ = send_cmd_checked(
                &mut hal,
                &mut next_id,
                HalCommand::ClaimDrmMaster,
                ack_timeout,
                &mut ui,
            );
        }
    }
    let mut display = explicit_display.or_else(|| {
        if auto_open_display && drm_yield == DrmYieldState::Holding {
            GuestDisplay::open()
        } else {
            None
        }
    });

    let _ = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::SetBrightness {
            percent: brightness,
        },
        ack_timeout,
        &mut ui,
    )?;
    let _ = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::SetVolume {
            level: snap.volume.min(snap.max_volume.max(1)),
            stream: Some(AudioStream::Media),
        },
        ack_timeout,
        &mut ui,
    )?;
    let mut last_rendered: Option<RenderFingerprint> = None;
    let render_if_changed = |disp: &mut Option<GuestDisplay>,
                             cur: &MzdStateShm,
                             ui: &mut DashboardState,
                             last_fp: &mut Option<RenderFingerprint>| {
        if let Some(fb) = disp.as_mut() {
            if cur.is_drm_failover() {
                return;
            }
            let fp = RenderFingerprint::capture(cur, ui);
            if last_fp.as_ref() != Some(&fp) {
                fb.render_and_present(cur, ui);
                *last_fp = Some(fp);
            }
        }
    };

    {
        let cur = shm.try_read().unwrap_or(snap);
        render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);
    }
    let ready_status = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::GuestReady { caps: 0 },
        ack_timeout,
        &mut ui,
    )?;
    if ready_status != AckStatus::Ok {
        return Err(format!("CmdGuestReady rejected: {ready_status:?}"));
    }
    println!("[hello-cmu] ready (CmdGuestReady acked; mzdd manages healthy)");

    // 4. Zero-spin event loop polling input.sock + hal.sock while checking state.shm (< 50 ns).
    //    Only re-renders when state, input, or the 1 Hz uptime clock actually changes (near-0% idle CPU).
    let mut handled_inputs: usize = 0;
    let mut last_snap = snap;
    while !STOP.load(Ordering::SeqCst) {
        let now = Instant::now();
        if let Some(live) = shm.try_read() {
            last_snap = live;
            let rev = live.is_reverse();
            if rev != last_reverse {
                last_reverse = rev;
                println!(
                    "[hello-cmu] FMVSS 111 Reverse transition: active={rev} drm_failover={}",
                    live.is_drm_failover()
                );
            }
        }

        // Request DRM master back (non-blocking) once mzdd finishes Reverse/Recovery failover.
        if drm_yield.is_ready_to_claim(&last_snap, now) {
            let id = next_id;
            next_id = next_id.wrapping_add(1).max(1);
            if hal.send_cmd(id, true, HalCommand::ClaimDrmMaster).is_ok() {
                drm_yield.begin_claim(id, now);
            }
        }

        loop {
            match input.try_recv() {
                Ok(Some(ev)) => {
                    handle_input(
                        &ev,
                        &last_snap,
                        &mut brightness,
                        &hal,
                        &mut next_id,
                        &mut ui,
                        Instant::now(),
                    );
                    handled_inputs += 1;
                    if let Some(limit) = max_input_events {
                        if handled_inputs >= limit {
                            let cur = shm.try_read().unwrap_or(last_snap);
                            render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);
                            return Ok(());
                        }
                    }
                }
                Ok(None) => break,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(format!("input.sock read failed: {e}")),
            }
        }

        loop {
            match hal.try_recv() {
                Ok(Some(HalFrame::Ack { id, ack })) => {
                    let cur = shm.try_read().unwrap_or(last_snap);
                    if drm_yield.on_ack(id, ack.status, &cur, Instant::now()) {
                        if display.is_none() && auto_open_display {
                            display = GuestDisplay::open();
                        }
                        let reclaimed = display.as_mut().map_or(true, GuestDisplay::reclaim_master);
                        if reclaimed {
                            drm_yield.mark_reclaimed();
                            last_rendered = None;
                            println!("[hello-cmu] DRM master reclaimed after failover");
                            render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);
                        } else {
                            drm_yield = DrmYieldState::Yielded {
                                reason: DrmYieldReason::Reverse,
                                acked_at: Instant::now(),
                                saw_failover: true,
                            };
                        }
                    }
                }
                Ok(Some(HalFrame::Event(HalEvent::ShutdownRequested {
                    reason,
                    deadline_ms,
                }))) => {
                    println!(
                        "[hello-cmu] shutdown requested ({reason:?}, budget={deadline_ms} ms) — flushing"
                    );
                    let cur = shm.try_read().unwrap_or(last_snap);
                    render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);
                    let id = next_id;
                    let _ = hal.send_cmd(id, true, HalCommand::PowerdownReady);
                    return Ok(());
                }
                Ok(Some(HalFrame::Event(HalEvent::YieldDrmMaster {
                    reason,
                    deadline_ms,
                }))) => {
                    println!(
                        "[hello-cmu] DRM yield requested ({reason:?}, budget={deadline_ms} ms) — dropping master"
                    );
                    if let Some(fb) = display.as_mut() {
                        fb.drop_master();
                    }
                    last_rendered = None;
                    let id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    let _ = hal.send_cmd(id, true, HalCommand::DrmYielded);
                    drm_yield.begin_yield(reason, id, Instant::now());
                }
                Ok(Some(HalFrame::Event(HalEvent::Tuner {
                    band,
                    freq_khz,
                    station,
                    ..
                }))) => {
                    ui.band = band;
                    ui.freq_khz = freq_khz;
                    ui.station = station.unwrap_or_default();
                }
                Ok(Some(HalFrame::Event(HalEvent::VolumeUi(vol)))) => {
                    if vol.user_initiated {
                        ui.last_input = if vol.music_muted {
                            format!("Volume {}/{} (Muted)", vol.level, vol.max_level)
                        } else {
                            format!("Volume {}/{}", vol.level, vol.max_level)
                        };
                    }
                    println!("[hello-cmu] hal volume_ui: {vol:?}");
                }
                Ok(Some(HalFrame::Event(ev))) => {
                    println!("[hello-cmu] hal event: {ev:?}");
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(());
                }
                Err(e) => return Err(format!("hal.sock decode failed: {e}")),
            }
        }

        let frame_now = Instant::now();
        if ui.is_animating() {
            let dt = frame_now
                .saturating_duration_since(ui.last_anim_at)
                .as_secs_f32();
            ui.last_anim_at = frame_now;
            ui.step_animations(dt);
        } else {
            ui.last_anim_at = frame_now;
        }

        let cur = shm.try_read().unwrap_or(last_snap);
        render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);

        let mut pfds = [
            libc::pollfd {
                fd: input.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: hal.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let poll_ms = if ui.is_animating() || drm_yield != DrmYieldState::Holding {
            16
        } else {
            100
        };
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, poll_ms) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll failed: {}", io::Error::last_os_error()));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    install_signals();
    let mut run_dir: Option<PathBuf> = None;
    let mut max_events: Option<usize> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                if let Some(v) = args.get(i + 1) {
                    run_dir = Some(PathBuf::from(v));
                    i += 2;
                } else {
                    eprintln!("error: missing value for --run-dir");
                    return ExitCode::from(2);
                }
            }
            "--max-events" => {
                if let Some(v) = args.get(i + 1) {
                    match v.parse() {
                        Ok(n) => max_events = Some(n),
                        Err(_) => {
                            eprintln!("error: invalid --max-events: {v}");
                            return ExitCode::from(2);
                        }
                    }
                    i += 2;
                } else {
                    eprintln!("error: missing value for --max-events");
                    return ExitCode::from(2);
                }
            }
            "-h" | "--help" => {
                println!("Usage: hello-cmu [--run-dir <DIR>] [--max-events <N>]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let dir = run_dir.unwrap_or_else(runtime_dir);
    match run_guest(&dir, max_events) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{
        HalAck, HalServer, InputServer, MzdFlags, ShutdownReason, StateShmWriter, StateSnapshot,
    };
    use std::process::Command;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("hello-cmu-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rust_starter_e2e_against_mock_mzdd() {
        let dir = temp_dir("rust");
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
            backlight_pct: 60,
            volume: 18,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let mut shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let srv_handle = thread::spawn(move || {
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };

            let mut cmds = Vec::new();
            // Expect startup sequence: SetBrightness, SetVolume, GuestReady
            while cmds.len() < 3 {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    cmds.push(cmd);
                    if want_ack {
                        hal_conn
                            .send_ack(
                                id,
                                HalAck {
                                    status: AckStatus::Ok,
                                    detail: String::new(),
                                    persisted: false,
                                },
                            )
                            .unwrap();
                    }
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }

            // Broadcast commander rotary (brightens display outside Reverse) + touch events.
            inp_srv.broadcast(&MzdInputEvent::rotary(100, RotaryId::Commander, 2, 1));
            inp_srv.broadcast(&MzdInputEvent::touch(110, 0, InputPhase::Down, 400, 240, 2));

            // Receive SetBrightness command triggered by the commander rotary event.
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && cmds.len() < 4 {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    cmds.push(cmd);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }

            // Flip Reverse in state.shm, then request ACC-OFF shutdown and verify PowerdownReady.
            let mut rev_snap = initial;
            rev_snap.flags |= MzdFlags::REVERSE_ACTIVE;
            shm_writer.publish(&rev_snap);
            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::AccOff,
                    deadline_ms: 250,
                })
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && cmds.len() < 5 {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    cmds.push(cmd);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            cmds
        });

        run_guest_with_display(&dir, None, false, None)
            .expect("rust starter must exit cleanly on ShutdownRequested");
        let cmds = srv_handle.join().unwrap();

        assert_eq!(cmds[0], HalCommand::SetBrightness { percent: 60 });
        assert_eq!(
            cmds[1],
            HalCommand::SetVolume {
                level: 18,
                stream: Some(AudioStream::Media),
            }
        );
        assert_eq!(cmds[2], HalCommand::GuestReady { caps: 0 });
        assert_eq!(cmds[3], HalCommand::SetBrightness { percent: 70 });
        assert_eq!(cmds[4], HalCommand::PowerdownReady);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rust_starter_renders_visual_dashboard_into_display_shm() {
        use mzd_protocol::{DisplayShmHost, DISPLAY_SHM_FILE};
        let dir = temp_dir("rust-disp");
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
            battery_mv: 12_800,
            backlight_pct: 75,
            volume: 24,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let _shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let srv_handle = thread::spawn(move || {
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            let mut acked = 0usize;
            while acked < 3 {
                if let Some(HalFrame::Command { id, want_ack, .. }) = hal_conn.try_recv().unwrap() {
                    if want_ack {
                        hal_conn
                            .send_ack(
                                id,
                                HalAck {
                                    status: AckStatus::Ok,
                                    detail: String::new(),
                                    persisted: false,
                                },
                            )
                            .unwrap();
                    }
                    acked += 1;
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            hal_conn
                .send_event(HalEvent::Tuner {
                    band: RadioBand::Fm,
                    freq_khz: 99_500,
                    station: Some("MZD".to_string()),
                    radio_text: None,
                    pty: None,
                    stereo: true,
                    signal: 90,
                    hd_subchannel: None,
                })
                .unwrap();
            inp_srv.broadcast(&MzdInputEvent::touch(50, 0, InputPhase::Down, 400, 240, 1));
            thread::sleep(Duration::from_millis(40));
            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::AccOff,
                    deadline_ms: 250,
                })
                .unwrap();
        });

        run_guest_with_display(&dir, GuestDisplay::open_sim_shm(&disp_path), false, None)
            .expect("hello-cmu must render dashboard and exit cleanly on ShutdownRequested");
        srv_handle.join().unwrap();

        let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        let seq = disp_host
            .read_latest_xrgb(&mut frame)
            .expect("hello-cmu must present at least one frame to $MZD_SIM_DISPLAY_SHM");
        assert!(seq >= 2);
        let unique: std::collections::HashSet<u32> = frame.iter().copied().collect();
        assert!(
            unique.len() >= 16,
            "Rust hello-cmu dashboard must render smooth anti-aliased multi-color UI (got {} unique colors)",
            unique.len()
        );
        // Verify embedded Inter Regular & Bold render proportional widths (e.g., 'W' wider than 'i').
        let eng = FontEngine::global();
        for weight in [FontWeight::Regular, FontWeight::Bold] {
            let w_wide = eng.measure_width("W", 24.0, weight);
            let w_narrow = eng.measure_width("i", 24.0, weight);
            assert!(
                w_wide > w_narrow * 2.0,
                "Inter {weight:?} must be proportional (W={w_wide}, i={w_narrow})"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rust_starter_yields_and_reclaims_mzd_display_master_across_reverse_failover() {
        use mzd_protocol::{DisplayShmHost, DISPLAY_SHM_FILE};
        let dir = temp_dir("rust-drm-yield");
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
            battery_mv: 12_800,
            backlight_pct: 75,
            volume: 24,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let mut shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let disp_path_srv = disp_path.clone();
        let srv_handle = thread::spawn(move || {
            let ro_disp = DisplayShmHost::open_readonly(&disp_path_srv).unwrap();
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };

            // 1. Ack startup sequence (SetBrightness, SetVolume, GuestReady).
            let mut acked = 0usize;
            while acked < 3 {
                if let Some(HalFrame::Command { id, want_ack, .. }) = hal_conn.try_recv().unwrap() {
                    if want_ack {
                        hal_conn
                            .send_ack(
                                id,
                                HalAck {
                                    status: AckStatus::Ok,
                                    detail: String::new(),
                                    persisted: false,
                                },
                            )
                            .unwrap();
                    }
                    acked += 1;
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            // Wait for Frame 0 to be published before triggering Reverse.
            let deadline = Instant::now() + Duration::from_secs(2);
            while ro_disp.current_seq() < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            assert!(
                ro_disp.current_seq() >= 2,
                "Frame 0 must present before Reverse"
            );

            // 2. Engage Reverse -> emit EvtYieldDrmMaster and wait for CmdDrmYielded.
            let mut rev_snap = initial;
            rev_snap.flags |= MzdFlags::REVERSE_ACTIVE;
            shm_writer.publish(&rev_snap);
            hal_conn
                .send_event(HalEvent::YieldDrmMaster {
                    reason: DrmYieldReason::Reverse,
                    deadline_ms: 150,
                })
                .unwrap();

            let mut saw_yielded = false;
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Some(HalFrame::Command {
                    id,
                    want_ack,
                    cmd: HalCommand::DrmYielded,
                }) = hal_conn.try_recv().unwrap()
                {
                    rev_snap.flags |= MzdFlags::DRM_FAILOVER;
                    shm_writer.publish(&rev_snap);
                    if want_ack {
                        hal_conn
                            .send_ack(
                                id,
                                HalAck {
                                    status: AckStatus::Ok,
                                    detail: String::new(),
                                    persisted: false,
                                },
                            )
                            .unwrap();
                    }
                    saw_yielded = true;
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            assert!(
                saw_yielded,
                "hello-cmu must send CmdDrmYielded after EvtYieldDrmMaster"
            );

            // 3. While mzdd owns DRM failover, hello-cmu MUST NOT present frames to Display.
            thread::sleep(Duration::from_millis(20));
            let seq_frozen = ro_disp.current_seq();
            thread::sleep(Duration::from_millis(60));
            assert_eq!(
                ro_disp.current_seq(),
                seq_frozen,
                "hello-cmu must not write frames while DRM master is dropped"
            );

            // 4. Disengage Reverse & clear DRM_FAILOVER -> expect CmdClaimDrmMaster and live repaint!
            shm_writer.publish(&initial);
            let mut saw_claim = false;
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Some(HalFrame::Command {
                    id,
                    want_ack,
                    cmd: HalCommand::ClaimDrmMaster,
                }) = hal_conn.try_recv().unwrap()
                {
                    if want_ack {
                        hal_conn
                            .send_ack(
                                id,
                                HalAck {
                                    status: AckStatus::Ok,
                                    detail: String::new(),
                                    persisted: false,
                                },
                            )
                            .unwrap();
                    }
                    saw_claim = true;
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            assert!(
                saw_claim,
                "hello-cmu must send CmdClaimDrmMaster after failover ends"
            );

            let deadline = Instant::now() + Duration::from_secs(2);
            while ro_disp.current_seq() <= seq_frozen && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                ro_disp.current_seq() > seq_frozen,
                "hello-cmu must resume presenting frames after reclaim_master()"
            );

            // 5. Clean ACC-OFF shutdown.
            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::AccOff,
                    deadline_ms: 250,
                })
                .unwrap();
        });

        run_guest_with_display(&dir, GuestDisplay::open_sim_shm(&disp_path), false, None)
            .expect("hello-cmu must complete Reverse yield/reclaim lifecycle cleanly");
        srv_handle.join().unwrap();

        let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        assert!(disp_host.read_latest_xrgb(&mut frame).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ux_invariants_iso15008_floor_and_muted_quiescent_slate() {
        // Even if called with cap_px < 22, draw_text_clipped must clamp to >= 22 px cap-height
        // and produce smooth anti-aliased intermediate shades.
        let mut probe = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        draw_text_clipped(
            &mut probe,
            16,
            16,
            200,
            "HO",
            TextStyle::bold(10.0, 0xFFFFFF),
        );
        let w = DISPLAY_SHM_WIDTH as usize;
        let h = DISPLAY_SHM_HEIGHT as usize;
        let mut min_y = h;
        let mut max_y = 0usize;
        let mut aa_shades = 0usize;
        for y in 0..h {
            for &px in &probe[y * w..(y + 1) * w] {
                if px != 0 && px != 0xFFFFFF {
                    aa_shades += 1;
                }
                if (px & 0xFF) >= 0x80 {
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        let rendered_h = max_y.saturating_sub(min_y) + 1;
        assert!(
            rendered_h >= ISO15008_MIN_TEXT_PX,
            "rendered glyph height {rendered_h} px < ISO 15008 floor {ISO15008_MIN_TEXT_PX} px"
        );
        assert!(
            aa_shades >= 20,
            "expected smooth anti-aliased intermediate pixels on curved glyph 'O', got {aa_shades}"
        );

        // Muted volume bar MUST use Quiescent Neutral Slate (0x94A3B8), never red (0x9C3636).
        for night_flag in [0u32, MzdFlags::NIGHT_MODE] {
            let snap = MzdStateShm {
                flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::MUTED | night_flag,
                volume: 32,
                max_volume: 63,
                backlight_pct: 70,
                battery_mv: 12_800,
                ..MzdStateShm::default()
            };

            let mut ui = DashboardState::default();
            let mut fb = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
            render_dashboard_pixels(&mut fb, &snap, &mut ui);

            // Sample inside the muted volume pill bar fill (x = 428..760, y = 128..152).
            let bar_px = fb[140 * w + 460];
            assert_eq!(
                bar_px, MUTED_SLATE_XRGB,
                "muted volume bar must render Quiescent Neutral Slate (0x94A3B8), got 0x{bar_px:06X}"
            );
            assert!(
                !fb.contains(&0x9C3636),
                "legacy red muted color 0x9C3636 must never appear"
            );
        }
    }

    #[test]
    fn right_card_multi_digit_counters_never_clip() {
        let eng = FontEngine::global();
        let inner_w = (760 - 428) as f32; // 332 px
        for (label, value) in [
            ("Amp", "Bose (0–63)"),
            ("Amp", "Std (0–100)"),
            ("State", "#534"),
            ("State", "#1234567"),
            ("Frame", "#9876543"),
        ] {
            let lw = eng.measure_width(label, 22.0, FontWeight::Regular);
            let vw = eng.measure_width(value, 22.0, FontWeight::Regular);
            assert!(
                lw + vw + 24.0 <= inner_w,
                "right-card row '{label}' + '{value}' width ({:.1} + {:.1} + 24) exceeds {inner_w} px",
                lw,
                vw
            );
        }

        // Render an actual frame with 7-digit State & Frame counters and verify zero clipping.
        let snap = MzdStateShm {
            seq: 1_234_567,
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
            volume: 32,
            max_volume: 63,
            backlight_pct: 75,
            battery_mv: 12_600,
            ..MzdStateShm::default()
        };
        let mut ui = DashboardState {
            frame_count: 9_876_542,
            ..DashboardState::default()
        };
        let mut fb = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        render_dashboard_pixels(&mut fb, &snap, &mut ui);
        assert_eq!(ui.frame_count, 9_876_543);
    }

    #[test]
    fn render_fingerprint_skips_idle_redraws_and_detects_state_or_input_changes() {
        let mut snap = MzdStateShm {
            seq: 10,
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
            volume: 20,
            max_volume: 63,
            backlight_pct: 50,
            battery_mv: 12_600,
            ..MzdStateShm::default()
        };
        let mut ui = DashboardState::default();
        let fp1 = RenderFingerprint::capture(&snap, &ui);
        let fp2 = RenderFingerprint::capture(&snap, &ui);
        assert_eq!(fp1, fp2, "identical idle state must share fingerprint");

        snap.volume = 21;
        let fp3 = RenderFingerprint::capture(&snap, &ui);
        assert_ne!(fp2, fp3, "volume change must invalidate fingerprint");

        ui.last_input = "Touch (400, 240) · phase 1".to_string();
        let fp4 = RenderFingerprint::capture(&snap, &ui);
        assert_ne!(fp3, fp4, "input update must invalidate fingerprint");
    }

    #[test]
    fn volume_and_backlight_bars_are_directly_touch_draggable_1_to_1() {
        let snap = MzdStateShm {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
            volume: 20,
            max_volume: 63,
            backlight_pct: 50,
            battery_mv: 12_600,
            ..MzdStateShm::default()
        };
        let mut brightness = 50u8;
        let mut ui = DashboardState::default();
        let t0 = Instant::now();

        // Touch down near right end of Volume bar -> locks to VolumeSlider & emits SetVolume.
        let down = MzdInputEvent::touch(
            1,
            0,
            InputPhase::Down,
            (SLIDER_X + SLIDER_W) as i16,
            (VOL_BAR_Y + 12) as i16,
            0,
        );
        let cmd = apply_touch_event(&down, &snap, &mut brightness, &mut ui, t0);
        assert_eq!(ui.gesture, ActiveGesture::VolumeSlider);
        assert_eq!(
            cmd,
            Some(HalCommand::SetVolume {
                level: 63,
                stream: Some(AudioStream::Media),
            })
        );

        // Drag to midpoint -> perceptual inverse keeps thumb glued under finger (~23/63 for 0.5^1.47).
        let mv = MzdInputEvent::touch(
            2,
            0,
            InputPhase::Move,
            (SLIDER_X + SLIDER_W / 2) as i16,
            (VOL_BAR_Y + 12) as i16,
            1,
        );
        let cmd2 = apply_touch_event(
            &mv,
            &snap,
            &mut brightness,
            &mut ui,
            t0 + Duration::from_millis(16),
        );
        let expected_mid = volume_from_bar_frac(0.5, 63);
        assert_eq!(
            cmd2,
            Some(HalCommand::SetVolume {
                level: expected_mid,
                stream: Some(AudioStream::Media),
            })
        );
        assert!((perceptual_volume_fill(expected_mid, 63) - 0.5).abs() < 0.03);

        // Release clears drag override cleanly.
        let up = MzdInputEvent::touch(
            3,
            0,
            InputPhase::Up,
            (SLIDER_X + SLIDER_W / 2) as i16,
            (VOL_BAR_Y + 12) as i16,
            2,
        );
        let _ = apply_touch_event(
            &up,
            &snap,
            &mut brightness,
            &mut ui,
            t0 + Duration::from_millis(32),
        );
        assert_eq!(ui.gesture, ActiveGesture::None);
        assert!(ui.vol_drag_frac.is_none());

        // Touch & drag Backlight bar to 80% -> emits SetBrightness { percent: 80 }.
        let bl_x = (SLIDER_X as f32 + SLIDER_W as f32 * 0.80).round() as i16;
        let bl_down = MzdInputEvent::touch(4, 0, InputPhase::Down, bl_x, (BL_BAR_Y + 12) as i16, 3);
        let bl_cmd = apply_touch_event(
            &bl_down,
            &snap,
            &mut brightness,
            &mut ui,
            t0 + Duration::from_millis(50),
        );
        assert_eq!(ui.gesture, ActiveGesture::BacklightSlider);
        assert_eq!(bl_cmd, Some(HalCommand::SetBrightness { percent: 80 }));
        assert_eq!(brightness, 80);
    }

    #[test]
    fn carousel_swipe_follows_finger_1_to_1_and_springs_cleanly_to_idle() {
        let snap = MzdStateShm {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
            volume: 32,
            max_volume: 63,
            backlight_pct: 60,
            battery_mv: 12_600,
            steering_deg_x10: 180,
            speed_kph_x10: 480,
            gear: 4,
            ..MzdStateShm::default()
        };
        let mut brightness = 60u8;
        let mut ui = DashboardState::default();
        let t0 = Instant::now();

        // Start swipe in left card area (outside sliders), drag left 320 px (0.4 page) & release fast.
        let _ = apply_touch_event(
            &MzdInputEvent::touch(1, 0, InputPhase::Down, 260, 220, 0),
            &snap,
            &mut brightness,
            &mut ui,
            t0,
        );
        assert_eq!(ui.gesture, ActiveGesture::CarouselSwipe);

        let _ = apply_touch_event(
            &MzdInputEvent::touch(2, 0, InputPhase::Move, 60, 220, 1),
            &snap,
            &mut brightness,
            &mut ui,
            t0 + Duration::from_millis(32),
        );
        assert!(
            (ui.carousel_pos - 0.25).abs() < 0.01,
            "carousel must follow finger 1:1 (200px / 800px = 0.25), got {}",
            ui.carousel_pos
        );

        let _ = apply_touch_event(
            &MzdInputEvent::touch(3, 0, InputPhase::Up, 60, 220, 2),
            &snap,
            &mut brightness,
            &mut ui,
            t0 + Duration::from_millis(48),
        );
        assert_eq!(
            ui.target_page, 1,
            "fast leftward flick must advance to Page 1"
        );
        assert!(
            ui.is_animating(),
            "spring must animate smoothly after release"
        );

        // Step 60 fps spring frames until settled -> must settle strictly to 1.0 and stop animating!
        let mut fb = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        for _ in 0..90 {
            ui.step_animations(1.0 / 60.0);
            render_dashboard_pixels(&mut fb, &snap, &mut ui);
        }
        assert_eq!(ui.carousel_pos, 1.0);
        assert!(
            !ui.is_animating(),
            "spring must snap cleanly to rest so idle CPU returns to ~0%"
        );

        // Page 2 Bose Balance/Fader 2D pad drag + Center Stage spring reset.
        ui.carousel_pos = 2.0;
        ui.target_page = 2;
        let _ = apply_touch_event(
            &MzdInputEvent::touch(
                4,
                0,
                InputPhase::Down,
                (STAGE_PAD_X + 320) as i16,
                (STAGE_PAD_Y + 60) as i16,
                3,
            ),
            &snap,
            &mut brightness,
            &mut ui,
            t0 + Duration::from_secs(2),
        );
        assert_eq!(ui.gesture, ActiveGesture::StagePad);
        assert!(ui.stage_x > 0.5 && ui.stage_y < -0.5);
        render_dashboard_pixels(&mut fb, &snap, &mut ui);
        let _ = apply_touch_event(
            &MzdInputEvent::touch(
                5,
                0,
                InputPhase::Up,
                (STAGE_PAD_X + 320) as i16,
                (STAGE_PAD_Y + 60) as i16,
                4,
            ),
            &snap,
            &mut brightness,
            &mut ui,
            t0 + Duration::from_secs(2),
        );
        // Tap Center Stage button -> springs smoothly back to (0, 0).
        let _ = apply_touch_event(
            &MzdInputEvent::touch(
                6,
                0,
                InputPhase::Down,
                (STAGE_CENTER_BTN_X + 80) as i16,
                (STAGE_CENTER_BTN_Y + 25) as i16,
                5,
            ),
            &snap,
            &mut brightness,
            &mut ui,
            t0 + Duration::from_secs(2),
        );
        assert!(ui.stage_centering && ui.is_animating());
        for _ in 0..90 {
            ui.step_animations(1.0 / 60.0);
        }
        assert_eq!((ui.stage_x, ui.stage_y), (0.0, 0.0));
        assert!(!ui.is_animating());
    }

    #[test]
    fn c11_starter_compiles_strict_and_passes_e2e_against_mock_mzdd() {
        let dir = temp_dir("c11");
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let include_dir = manifest_dir.join("../../include");
        let c_src = manifest_dir.join("c/hello_cmu.c");
        let bin_path = dir.join("hello_cmu_c");

        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
        let compile = Command::new(&cc)
            .args([
                "-std=c11",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wpedantic",
                "-I",
                include_dir.to_str().unwrap(),
                c_src.to_str().unwrap(),
                "-o",
                bin_path.to_str().unwrap(),
            ])
            .output()
            .expect("failed to invoke C compiler");
        assert!(
            compile.status.success(),
            "C11 compile failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&compile.stdout),
            String::from_utf8_lossy(&compile.stderr)
        );

        use mzd_protocol::{DisplayShmHost, DISPLAY_SHM_FILE};
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON
                | MzdFlags::HAL_READY
                | MzdFlags::REVERSE_ACTIVE
                | MzdFlags::MUTED,
            backlight_pct: 70,
            volume: 22,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let _shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
        let disp_host = DisplayShmHost::create(&disp_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let srv_handle = thread::spawn(move || {
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            let mut hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };

            let mut cmds = Vec::new();
            while cmds.len() < 3 {
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
                    cmds.push(cmd);
                    if want_ack {
                        hal_conn
                            .send_ack(
                                id,
                                HalAck {
                                    status: AckStatus::Ok,
                                    detail: String::new(),
                                    persisted: false,
                                },
                            )
                            .unwrap();
                    }
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }

            inp_srv.broadcast(&MzdInputEvent::rotary(200, RotaryId::Commander, 1, 1));
            inp_srv.broadcast(&MzdInputEvent::button(210, CarKey::Home, true, 2));
            // Give the C11 Guest a moment to consume input events before requesting shutdown.
            thread::sleep(Duration::from_millis(20));

            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::User,
                    deadline_ms: 250,
                })
                .unwrap();

            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && cmds.len() < 4 {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    cmds.push(cmd);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            cmds
        });

        let run = Command::new(&bin_path)
            .env("MZD_RUN_DIR", &dir)
            .env(mzd_protocol::ENV_SIM_DISPLAY_SHM, &disp_path)
            .output()
            .expect("failed to execute compiled hello_cmu_c binary");
        let cmds = srv_handle.join().unwrap();

        let stdout = String::from_utf8_lossy(&run.stdout);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(
            run.status.success(),
            "hello_cmu_c failed ({:?}):\nstdout: {stdout}\nstderr: {stderr}",
            run.status
        );
        assert!(stdout.contains("reverse=1"), "stdout:\n{stdout}");
        assert!(stdout.contains("commander"), "stdout:\n{stdout}");
        assert_eq!(cmds[0], HalCommand::SetBrightness { percent: 70 });
        assert_eq!(
            cmds[1],
            HalCommand::SetVolume {
                level: 22,
                stream: Some(AudioStream::Media),
            }
        );
        assert_eq!(cmds[2], HalCommand::GuestReady { caps: 0 });
        assert_eq!(cmds[3], HalCommand::PowerdownReady);

        // Verify C11 muted volume bar uses Quiescent Neutral Slate (0x94A3B8), never red.
        let mut c_frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        let c_seq = disp_host
            .read_latest_xrgb(&mut c_frame)
            .expect("hello_cmu_c must present at least one frame to $MZD_SIM_DISPLAY_SHM");
        assert!(c_seq >= 1);
        let c_bar_px = c_frame[140 * DISPLAY_SHM_WIDTH as usize + 450];
        assert_eq!(
            c_bar_px, MUTED_SLATE_XRGB,
            "C11 muted volume bar must render Quiescent Neutral Slate (0x94A3B8), got 0x{c_bar_px:06X}"
        );
        assert!(
            !c_frame.contains(&0x9C3636),
            "C11 template must never render legacy red muted color 0x9C3636"
        );

        // Regression [P1-1]: 0-byte state.shm and symlink state.shm must exit cleanly (code 1), never SIGBUS.
        let bad_dir = temp_dir("c11-bad-shm");
        std::fs::File::create(endpoint_path(&bad_dir, STATE_SHM_FILE)).unwrap();
        let bad_run = Command::new(&bin_path)
            .env("MZD_RUN_DIR", &bad_dir)
            .output()
            .expect("failed to execute hello_cmu_c against 0-byte state.shm");
        assert_eq!(
            bad_run.status.code(),
            Some(1),
            "0-byte state.shm must exit(1) without SIGBUS: status={:?} stderr={}",
            bad_run.status,
            String::from_utf8_lossy(&bad_run.stderr)
        );
        let _ = std::fs::remove_dir_all(&bad_dir);

        let sym_dir = temp_dir("c11-sym-shm");
        std::os::unix::fs::symlink(
            endpoint_path(&dir, STATE_SHM_FILE),
            endpoint_path(&sym_dir, STATE_SHM_FILE),
        )
        .unwrap();
        let sym_run = Command::new(&bin_path)
            .env("MZD_RUN_DIR", &sym_dir)
            .output()
            .expect("failed to execute hello_cmu_c against symlink state.shm");
        assert_eq!(
            sym_run.status.code(),
            Some(1),
            "symlink state.shm must be rejected via O_NOFOLLOW: status={:?}",
            sym_run.status
        );
        let _ = std::fs::remove_dir_all(&sym_dir);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
