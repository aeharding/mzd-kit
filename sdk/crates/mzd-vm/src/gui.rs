// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-platform native HiDPI zero-X11 `mzd-vm` graphical simulator (`mzd-vm run --gui`).
//!
//! Styled with authentic GNOME Adwaita / COSMIC visual language (warm neutral surfaces,
//! Adwaita Blue `#3584E4` accent, `12 px` preference-group cards with internal hairline
//! dividers, `8 px` buttons, clean proportional sans-serif typography — zero monospace,
//! zero quad shadows) and automatic OS Light/Dark detection (`iced 0.14`, `tiny-skia`,
//! `cosmic-text`, strictly ZERO X11/XCB/XWayland and ZERO `wgpu`):
//! - macOS (Cocoa / Retina, follows macOS Light/Dark appearance)
//! - Linux Wayland-only (COSMIC, GNOME, KDE, WSL2+WSLg, follows XDG Desktop Portal theme)
#![forbid(unsafe_code)]

use crate::render::{
    CMU_H, CMU_W, FrameSource, capture_screenshot, compose_from_snapshot, read_state_or_default,
    render_stopped_screen,
};
use crate::{DiagnosticLogContext, GuestController, GuestProcessState, dump_diagnostic_log};
use iced::advanced::graphics::core::Bytes;
use iced::border::{self, Radius};
use iced::font::{Family, Weight};
use iced::futures::Stream;
use iced::keyboard::{self, key};
use iced::mouse::{self, ScrollDelta};
use iced::theme::{Mode, Palette};
use iced::widget::{
    button, canvas, column, container, image, mouse_area, progress_bar, row, rule, slider, space,
    stack, text, toggler,
};
use iced::{
    Alignment, Background, Border, Color, ContentFit, Element, Font, Length, Padding, Point,
    Rectangle, Renderer, Shadow, Size, Subscription, Task, Theme, window,
};
use mzd_protocol::{
    AudioStream, CameraSignalState, CarKey, DISPLAY_SHM_FILE, DisplayShmHost, HAL_SOCK_FILE,
    HalClient, HalCommand, IgnitionState, InputPhase, MzdFlags, MzdInputEvent, MzdStateShm,
    ReverseSource, RotaryId, STATE_SHM_FILE, SimInject, StateShmReader, VehicleGear, VideoStandard,
    endpoint_path,
};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HEADER_H: f32 = 48.0;
const WIN_W: f32 = 1160.0;
const WIN_H: f32 = 648.0;
const MIN_WIN_W: f32 = 980.0;
const MIN_WIN_H: f32 = 560.0;

const DISPLAY_W: f32 = CMU_W as f32;
const DISPLAY_H: f32 = CMU_H as f32;
const DISPLAY_BEZEL_PAD: f32 = 4.0;
const LEFT_COL_W: f32 = DISPLAY_W + DISPLAY_BEZEL_PAD * 2.0;
const SIDEBAR_W: f32 = 304.0;
const BODY_H: f32 = DISPLAY_H + DISPLAY_BEZEL_PAD * 2.0 + 12.0 + 62.0;

const TOAST_DURATION: Duration = Duration::from_secs(3);
const FPS_WINDOW: Duration = Duration::from_secs(1);
const FPS_DECAY_DELAY: Duration = Duration::from_millis(1100);
const FPS_MAX_SAMPLES: usize = 256;
const RGBA_POOL_MAX_SLOTS: usize = 6;
const MAX_UI_LOG_ENTRIES: usize = 128;
const SHM_POLL_INTERVAL: Duration = Duration::from_millis(4);
/// Minimum interval between HeaderBar (`Frame #N` / `fps`) & Telemetry (`State #N`) text redraws
/// while actively streaming at high FPS, avoiding 60 Hz `cosmic-text` shaping and dual damage rects.
/// Single interactions and `1 Hz` idle ticks (`> 160 ms` apart) update immediately.
const HUD_COALESCE_INTERVAL: Duration = Duration::from_millis(160);
/// Always use bilinear filtering for the `800×480` CMU display viewport so fractional HiDPI scales
/// (`125%–150%`) render smooth Inter stems continuously without motion-to-rest filter shimmer.
pub(crate) const DISPLAY_FILTER: image::FilterMethod = image::FilterMethod::Linear;

const FONT_REGULAR: Font = Font::DEFAULT;

const FONT_MEDIUM: Font = Font {
    family: Family::SansSerif,
    weight: Weight::Medium,
    ..Font::DEFAULT
};

const FONT_SEMIBOLD: Font = Font {
    family: Family::SansSerif,
    weight: Weight::Semibold,
    ..Font::DEFAULT
};

// ---------------------------------------------------------------------------
// GNOME Adwaita / COSMIC Adaptive Light & Dark Surface Tokens (Zero Shadows)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct NativeTokens {
    window_bg: Color,
    header_bg: Color,
    card_bg: Color,
    border: Color,
    divider: Color,
    btn_bg: Color,
    btn_hover: Color,
    btn_press: Color,
    btn_border: Color,
    accent: Color,
    accent_hover: Color,
    accent_press: Color,
    text: Color,
    text_muted: Color,
    pill_neutral_bg: Color,
    success_fg: Color,
    success_bg: Color,
    warning_fg: Color,
    warning_bg: Color,
    danger_fg: Color,
    danger_bg: Color,
    danger_btn_bg: Color,
    danger_btn_hover: Color,
    success_btn_bg: Color,
    success_btn_hover: Color,
    switch_off: Color,
    track_bg: Color,
    thumb_border: Color,
}

impl NativeTokens {
    const fn dark() -> Self {
        Self {
            window_bg: Color::from_rgb(0.141, 0.141, 0.141), // #242424 Adwaita Dark
            header_bg: Color::from_rgb(0.173, 0.173, 0.173), // #2C2C2C HeaderBar
            card_bg: Color::from_rgb(0.188, 0.188, 0.188),   // #303030 AdwPreferencesGroup
            border: Color::from_rgb(0.247, 0.247, 0.247),    // #3F3F3F
            divider: Color::from_rgb(0.243, 0.243, 0.243),   // #3E3E3E
            btn_bg: Color::from_rgb(0.235, 0.235, 0.235),    // #3C3C3C
            btn_hover: Color::from_rgb(0.278, 0.278, 0.278), // #474747
            btn_press: Color::from_rgb(0.200, 0.200, 0.200), // #333333
            btn_border: Color::from_rgb(0.286, 0.286, 0.286), // #494949
            accent: Color::from_rgb(0.208, 0.518, 0.894),    // #3584E4 Adwaita Blue
            accent_hover: Color::from_rgb(0.286, 0.576, 0.918), // #4993EA
            accent_press: Color::from_rgb(0.165, 0.447, 0.788), // #2A72C9
            text: Color::from_rgb(0.949, 0.949, 0.949),      // #F2F2F2
            text_muted: Color::from_rgb(0.651, 0.651, 0.651), // #A6A6A6
            pill_neutral_bg: Color::from_rgb(0.235, 0.235, 0.235), // #3C3C3C
            success_fg: Color::from_rgb(0.341, 0.890, 0.537), // #57E389
            success_bg: Color::from_rgb(0.125, 0.235, 0.173), // #203C2C
            warning_fg: Color::from_rgb(0.973, 0.894, 0.361), // #F8E45C
            warning_bg: Color::from_rgb(0.247, 0.208, 0.102), // #3F351A
            danger_fg: Color::from_rgb(1.000, 0.482, 0.388), // #FF7B63
            danger_bg: Color::from_rgb(0.282, 0.122, 0.133), // #481F22
            danger_btn_bg: Color::from_rgb(0.753, 0.110, 0.157), // #C01C28
            danger_btn_hover: Color::from_rgb(0.878, 0.106, 0.141), // #E01B24
            success_btn_bg: Color::from_rgb(0.149, 0.635, 0.412), // #26A269
            success_btn_hover: Color::from_rgb(0.180, 0.761, 0.494), // #2EC27E
            switch_off: Color::from_rgb(0.302, 0.302, 0.302), // #4D4D4D
            track_bg: Color::from_rgb(0.275, 0.275, 0.275),  // #464646
            thumb_border: Color::from_rgb(0.188, 0.188, 0.188),
        }
    }

    const fn light() -> Self {
        Self {
            window_bg: Color::from_rgb(0.980, 0.980, 0.980), // #FAFAFA Adwaita Light
            header_bg: Color::from_rgb(1.000, 1.000, 1.000), // #FFFFFF HeaderBar
            card_bg: Color::from_rgb(1.000, 1.000, 1.000),   // #FFFFFF AdwPreferencesGroup
            border: Color::from_rgb(0.878, 0.878, 0.878),    // #E0E0E0
            divider: Color::from_rgb(0.914, 0.914, 0.914),   // #E9E9E9
            btn_bg: Color::from_rgb(0.922, 0.922, 0.922),    // #EBEBEB
            btn_hover: Color::from_rgb(0.878, 0.878, 0.878), // #E0E0E0
            btn_press: Color::from_rgb(0.824, 0.824, 0.824), // #D2D2D2
            btn_border: Color::from_rgb(0.843, 0.843, 0.843), // #D7D7D7
            accent: Color::from_rgb(0.208, 0.518, 0.894),    // #3584E4 Adwaita Blue
            accent_hover: Color::from_rgb(0.110, 0.443, 0.847), // #1C71D8
            accent_press: Color::from_rgb(0.102, 0.373, 0.706), // #1A5FB4
            text: Color::from_rgb(0.141, 0.141, 0.141),      // #242424
            text_muted: Color::from_rgb(0.369, 0.369, 0.369), // #5E5E5E
            pill_neutral_bg: Color::from_rgb(0.922, 0.922, 0.922), // #EBEBEB
            success_fg: Color::from_rgb(0.118, 0.525, 0.337), // #1E8656
            success_bg: Color::from_rgb(0.890, 0.965, 0.925), // #E3F6EC
            warning_fg: Color::from_rgb(0.659, 0.349, 0.000), // #A85900
            warning_bg: Color::from_rgb(0.996, 0.953, 0.863), // #FEF3DC
            danger_fg: Color::from_rgb(0.753, 0.110, 0.157), // #C01C28
            danger_bg: Color::from_rgb(0.992, 0.910, 0.918), // #FDE8EA
            danger_btn_bg: Color::from_rgb(0.753, 0.110, 0.157), // #C01C28
            danger_btn_hover: Color::from_rgb(0.647, 0.114, 0.176), // #A51D2D
            success_btn_bg: Color::from_rgb(0.149, 0.635, 0.412), // #26A269
            success_btn_hover: Color::from_rgb(0.118, 0.525, 0.337), // #1E8656
            switch_off: Color::from_rgb(0.808, 0.808, 0.808), // #CECECE
            track_bg: Color::from_rgb(0.867, 0.867, 0.867),  // #DDDDDD
            thumb_border: Color::from_rgb(0.745, 0.745, 0.745),
        }
    }

    const fn for_mode(light: bool) -> Self {
        if light { Self::light() } else { Self::dark() }
    }
}

fn adwaita_theme(light: bool) -> Theme {
    let tok = NativeTokens::for_mode(light);
    Theme::custom(
        if light {
            "AdwaitaLight".to_string()
        } else {
            "AdwaitaDark".to_string()
        },
        Palette {
            background: tok.window_bg,
            text: tok.text,
            primary: tok.accent,
            success: tok.success_fg,
            warning: tok.warning_fg,
            danger: tok.danger_fg,
        },
    )
}

fn resolve_env_theme_override() -> Option<bool> {
    let v = std::env::var("ICED_THEME").ok()?;
    if v.eq_ignore_ascii_case("light") {
        Some(true)
    } else if v.eq_ignore_ascii_case("dark") {
        Some(false)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Zero-Shadow Adwaita / COSMIC Widget Styles (Wayland `iced_tiny_skia` Safe)
// ---------------------------------------------------------------------------

fn window_canvas_style(tok: NativeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(tok.window_bg)),
        text_color: Some(tok.text),
        shadow: Shadow::default(),
        snap: true,
        ..container::Style::default()
    }
}

fn headerbar_style(tok: NativeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(tok.header_bg)),
        text_color: Some(tok.text),
        shadow: Shadow::default(),
        snap: true,
        ..container::Style::default()
    }
}

fn group_card_style(tok: NativeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(tok.card_bg)),
        text_color: Some(tok.text),
        border: Border {
            color: tok.border,
            width: 1.0,
            radius: Radius::from(12.0),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

fn screen_frame_style(tok: NativeTokens) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(Color::from_rgb(0.055, 0.055, 0.063))),
        border: Border {
            color: tok.border,
            width: 1.0,
            radius: Radius::from(8.0),
        },
        shadow: Shadow::default(),
        snap: true,
        ..container::Style::default()
    }
}

fn status_pill_style(bg: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(bg)),
        border: Border {
            radius: Radius::from(999.0),
            ..Border::default()
        },
        shadow: Shadow::default(),
        snap: true,
        ..container::Style::default()
    }
}

fn hairline_rule_style(color: Color) -> impl Fn(&Theme) -> rule::Style {
    move |_| rule::Style {
        color,
        radius: Radius::from(0.0),
        fill_mode: rule::FillMode::Full,
        snap: true,
    }
}

fn adw_button_style(tok: NativeTokens) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match status {
            button::Status::Active => tok.btn_bg,
            button::Status::Hovered => tok.btn_hover,
            button::Status::Pressed => tok.btn_press,
            button::Status::Disabled => tok.card_bg,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if matches!(status, button::Status::Disabled) {
                tok.text_muted
            } else {
                tok.text
            },
            border: Border {
                color: tok.btn_border,
                width: 1.0,
                radius: Radius::from(8.0),
            },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

fn adw_suggested_button_style(
    tok: NativeTokens,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match status {
            button::Status::Active => tok.accent,
            button::Status::Hovered => tok.accent_hover,
            button::Status::Pressed => tok.accent_press,
            button::Status::Disabled => tok.switch_off,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: Color::WHITE,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::from(8.0),
            },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

fn adw_tinted_button_style(
    base: Color,
    hover: Color,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match status {
            button::Status::Active | button::Status::Disabled => base,
            button::Status::Hovered | button::Status::Pressed => hover,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: Color::WHITE,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: Radius::from(8.0),
            },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

fn adw_switch_style(
    tok: NativeTokens,
    on_color: Color,
) -> impl Fn(&Theme, toggler::Status) -> toggler::Style {
    move |_, status| {
        let is_on = match status {
            toggler::Status::Active { is_toggled }
            | toggler::Status::Hovered { is_toggled }
            | toggler::Status::Disabled { is_toggled } => is_toggled,
        };
        let bg = if is_on { on_color } else { tok.switch_off };
        toggler::Style {
            background: Background::Color(bg),
            background_border_width: 0.0,
            background_border_color: Color::TRANSPARENT,
            foreground: Background::Color(Color::WHITE),
            foreground_border_width: 0.0,
            foreground_border_color: Color::TRANSPARENT,
            text_color: Some(tok.text),
            border_radius: None,
            padding_ratio: 0.14,
        }
    }
}

fn adw_progress_style(track: Color, fill: Color) -> impl Fn(&Theme) -> progress_bar::Style {
    move |_| progress_bar::Style {
        background: Background::Color(track),
        bar: Background::Color(fill),
        border: border::rounded(999.0),
    }
}

fn adw_slider_style(tok: NativeTokens) -> impl Fn(&Theme, slider::Status) -> slider::Style {
    move |_, status| {
        let radius = match status {
            slider::Status::Active => 8.0,
            slider::Status::Hovered | slider::Status::Dragged => 9.0,
        };
        slider::Style {
            rail: slider::Rail {
                backgrounds: (
                    Background::Color(tok.accent),
                    Background::Color(tok.track_bg),
                ),
                width: 4.0,
                border: border::rounded(999.0),
            },
            handle: slider::Handle {
                shape: slider::HandleShape::Circle { radius },
                background: Background::Color(Color::WHITE),
                border_width: 1.5,
                border_color: match status {
                    slider::Status::Active => tok.thumb_border,
                    slider::Status::Hovered | slider::Status::Dragged => tok.accent,
                },
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Public Entry & IPC / Pixel Helpers
// ---------------------------------------------------------------------------

/// Options controlling the native `mzd-vm` GUI session.
pub struct GuiOptions<'a> {
    pub run_dir: &'a Path,
    pub display_host: &'a DisplayShmHost,
    pub guest_id: &'a str,
    pub guest_controller: Option<Arc<Mutex<GuestController>>>,
}

/// Persistent non-blocking `hal.sock` client for zero-stall 60–100 Hz GUI event injection.
struct FastInjector {
    hal_path: PathBuf,
    client: Option<HalClient>,
    next_id: u32,
}

impl FastInjector {
    fn new(run_dir: &Path) -> Self {
        Self {
            hal_path: endpoint_path(run_dir, HAL_SOCK_FILE),
            client: None,
            next_id: 5000,
        }
    }

    fn ensure_connected(&mut self) -> Option<&mut HalClient> {
        if self.client.is_none()
            && let Ok(cli) = HalClient::connect(&self.hal_path)
            && cli.set_nonblocking(true).is_ok()
        {
            self.client = Some(cli);
        }
        self.client.as_mut()
    }

    fn drain(&mut self) {
        if let Some(cli) = self.client.as_mut() {
            for _ in 0..32 {
                match cli.try_recv() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        self.client = None;
                        break;
                    }
                }
            }
        }
    }

    fn send_inject(&mut self, inj: SimInject) {
        self.drain();
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        if let Some(cli) = self.ensure_connected()
            && cli.send_cmd(id, false, HalCommand::SimInject(inj)).is_err()
        {
            self.client = None;
        }
    }

    fn tap_button(&mut self, key: CarKey) {
        self.send_inject(SimInject::Input(MzdInputEvent::button(0, key, true, 0)));
        self.send_inject(SimInject::Input(MzdInputEvent::button(0, key, false, 0)));
    }
}

/// Minimal optical state affecting `apply_display_optics()` on Guest frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DisplayOpticsKey {
    reverse: bool,
    blanked: bool,
    scrim_alpha: u8,
}

impl DisplayOpticsKey {
    fn from_state(s: &MzdStateShm) -> Self {
        let blanked = s.has_flag(MzdFlags::SCREEN_OFF)
            || s.has_flag(MzdFlags::STEALTH_DARK)
            || (s.is_hal_ready() && s.backlight_pct == 0);
        Self {
            reverse: s.is_reverse(),
            blanked,
            scrim_alpha: s.scrim_alpha,
        }
    }
}

/// Mode-aware fingerprint of the composed `800×480` display frame.
///
/// Crucially, in `Guest` mode, unrelated `state.shm` changes (`state_seq`, volume, steering,
/// non-zero backlight, gear, speed) do NOT invalidate the framebuffer or trigger redundant
/// `1.5 MiB` RGBA uploads / fake FPS increments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameCacheKey {
    ReverseFailover {
        camera_sig_state: u8,
        steering_deg: i32,
    },
    Stopped {
        acc_on: bool,
        exit_code: i32,
        night_mode: bool,
    },
    BootPrompt {
        night_mode: bool,
    },
    Guest {
        display_seq: u32,
        optics: DisplayOpticsKey,
    },
    Waiting {
        night_mode: bool,
        acc_on: bool,
        volume: u8,
        max_volume: u8,
        backlight_pct: u8,
        battery_mv: u16,
        optics: DisplayOpticsKey,
    },
}

impl FrameCacheKey {
    fn from_state(display_seq: u32, s: &MzdStateShm, guest_state: GuestProcessState) -> Self {
        if s.is_drm_failover() {
            if s.is_reverse() {
                let steering_deg = (f32::from(s.steering_deg_x10) * 0.1)
                    .round()
                    .clamp(-45.0, 45.0) as i32;
                Self::ReverseFailover {
                    camera_sig_state: s.camera_sig_state,
                    steering_deg,
                }
            } else {
                Self::BootPrompt {
                    night_mode: s.is_night_mode(),
                }
            }
        } else if let Some(exit_code) = guest_state.exit_code() {
            Self::Stopped {
                acc_on: s.is_acc_on(),
                exit_code,
                night_mode: s.is_night_mode(),
            }
        } else if display_seq != 0 {
            Self::Guest {
                display_seq,
                optics: DisplayOpticsKey::from_state(s),
            }
        } else {
            Self::Waiting {
                night_mode: s.is_night_mode(),
                acc_on: s.is_acc_on(),
                volume: s.volume,
                max_volume: s.max_volume,
                backlight_pct: s.backlight_pct,
                battery_mv: s.battery_mv,
                optics: DisplayOpticsKey::from_state(s),
            }
        }
    }
}

/// Convert a raw `display.shm` seqlock sequence (`2, 4, 6, ...`) into the 1-based Guest frame count.
#[inline]
pub(crate) const fn guest_frame_number(seq: u32) -> u32 {
    seq / 2
}

/// Convert a software `0x00RRGGBB` XRGB8888 framebuffer in-place into tightly packed `RGBA8888`
/// bytes without per-pixel bounds checks or allocations.
pub(crate) fn xrgb_to_rgba_into(src_xrgb: &[u32], dst_rgba: &mut [u8]) {
    let (dst_chunks, _) = dst_rgba.as_chunks_mut::<4>();
    for (&px, dst) in src_xrgb.iter().zip(dst_chunks.iter_mut()) {
        *dst = [
            ((px >> 16) & 0xFF) as u8,
            ((px >> 8) & 0xFF) as u8,
            (px & 0xFF) as u8,
            0xFF,
        ];
    }
}

/// Convert a software `0x00RRGGBB` XRGB8888 framebuffer into tightly packed `RGBA8888` bytes
/// for `iced::widget::image::Handle::from_rgba` (`image-without-codecs`).
#[cfg(test)]
pub(crate) fn xrgb_to_rgba(src_xrgb: &[u32]) -> Vec<u8> {
    let mut out = vec![0u8; src_xrgb.len() * 4];
    xrgb_to_rgba_into(src_xrgb, &mut out);
    out
}

/// Bounded ring pool of `1.5 MiB` `Bytes` buffers recycled via `Bytes::try_into_mut()` once
/// `iced_tiny_skia`'s damage-diff layer stack releases prior frames (zero per-frame `mmap`/page
/// faults at 60 fps).
struct RgbaBufferPool {
    ring: VecDeque<Bytes>,
}

impl RgbaBufferPool {
    fn new() -> Self {
        Self {
            ring: VecDeque::with_capacity(RGBA_POOL_MAX_SLOTS),
        }
    }

    fn encode_xrgb(&mut self, src_xrgb: &[u32]) -> Bytes {
        let byte_len = src_xrgb.len() * 4;
        let mut recycled = None;
        for _ in 0..self.ring.len() {
            if let Some(candidate) = self.ring.pop_front()
                && candidate.len() == byte_len
            {
                match candidate.try_into_mut() {
                    Ok(mut buf) => {
                        xrgb_to_rgba_into(src_xrgb, &mut buf);
                        recycled = Some(buf.freeze());
                        break;
                    }
                    Err(still_shared) => self.ring.push_back(still_shared),
                }
            }
        }
        let frozen = recycled.unwrap_or_else(|| {
            let mut raw = vec![0u8; byte_len];
            xrgb_to_rgba_into(src_xrgb, &mut raw);
            Bytes::from(raw)
        });
        if self.ring.len() >= RGBA_POOL_MAX_SLOTS {
            self.ring.pop_front();
        }
        self.ring.push_back(frozen.clone());
        frozen
    }
}

/// Bounded 1-second sliding-window FPS meter for live presented CMU display frames.
struct FpsMeter {
    samples: VecDeque<Instant>,
}

impl FpsMeter {
    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(FPS_MAX_SAMPLES),
        }
    }

    fn record(&mut self, now: Instant) -> u32 {
        if self.samples.len() >= FPS_MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(now);
        self.prune(now)
    }

    fn prune(&mut self, now: Instant) -> u32 {
        while let Some(&oldest) = self.samples.front() {
            if now.saturating_duration_since(oldest) > FPS_WINDOW {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        self.samples.len() as u32
    }

    fn newest(&self) -> Option<Instant> {
        self.samples.back().copied()
    }
}

/// Convert `RGBA8888` screenshot bytes into `0x00RRGGBB` pixels for `crate::png::write_xrgb_png`.
pub(crate) fn rgba_to_xrgb(src_rgba: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(src_rgba.len() / 4);
    for &[r, g, b, _a] in src_rgba.as_chunks::<4>().0 {
        out.push((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b));
    }
    out
}

/// Map a point inside a display widget rectangle to clamped `0..799 × 0..479` CMU touch coordinates.
pub(crate) fn map_point_to_cmu(local: Point, size: Size) -> (i16, i16) {
    if size.width <= 0.0 || size.height <= 0.0 {
        return (0, 0);
    }
    let nx = (local.x / size.width).clamp(0.0, 1.0);
    let ny = (local.y / size.height).clamp(0.0, 1.0);
    let sx = (nx * (CMU_W as f32)).floor().clamp(0.0, (CMU_W - 1) as f32) as i16;
    let sy = (ny * (CMU_H as f32)).floor().clamp(0.0, (CMU_H - 1) as f32) as i16;
    (sx, sy)
}

/// Accumulate smooth line/pixel scroll deltas into integer rotary detents.
pub(crate) fn accumulate_scroll_steps(accum: &mut f32, delta: ScrollDelta) -> i16 {
    let lines = match delta {
        ScrollDelta::Lines { y, .. } => y,
        ScrollDelta::Pixels { y, .. } => y / 24.0,
    };
    *accum += lines;
    let steps = accum.trunc() as i16;
    if steps != 0 {
        *accum -= f32::from(steps);
    }
    steps
}

/// Perceptual volume bar fill (`docs/mazda-ux-invariants.md` Section 1):
/// `vis = norm.powf(0.68)`, preserving exact `0.0 -> 0.0` and `1.0 -> 1.0`.
pub(crate) fn perceptual_volume_fill(volume: u8, max_volume: u8) -> f32 {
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

/// Invisible transparent touch/scroll hit target stacked over the `800×480` CMU display image.
///
/// Emits zero primitives (no click ripple) and forwards touch/scroll events directly over the
/// shared non-blocking `FastInjector` without publishing `iced` `Message`s, eliminating redundant
/// `125–1000 Hz` GUI `view()`/`layout()`/`present()` amplification during mouse drags.
struct ScreenTouchOverlay {
    injector: Arc<Mutex<FastInjector>>,
}

#[derive(Default)]
struct ScreenOverlayState {
    dragging: bool,
    last_pos: Option<(i16, i16)>,
    scroll_accum: f32,
}

impl canvas::Program<Message> for ScreenTouchOverlay {
    type State = ScreenOverlayState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        let canvas::Event::Mouse(mouse_event) = event else {
            return None;
        };
        match *mouse_event {
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let local = cursor.position_in(bounds)?;
                state.dragging = true;
                let (x, y) = map_point_to_cmu(local, bounds.size());
                state.last_pos = Some((x, y));
                if let Ok(mut inj) = self.injector.lock() {
                    inj.send_inject(SimInject::Input(MzdInputEvent::touch(
                        0,
                        0,
                        InputPhase::Down,
                        x,
                        y,
                        0,
                    )));
                }
                Some(canvas::Action::capture())
            }
            mouse::Event::CursorMoved { .. } if state.dragging => {
                let pos = cursor.position()?;
                let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                let (x, y) = map_point_to_cmu(local, bounds.size());
                if state.last_pos != Some((x, y)) {
                    state.last_pos = Some((x, y));
                    if let Ok(mut inj) = self.injector.lock() {
                        inj.send_inject(SimInject::Input(MzdInputEvent::touch(
                            0,
                            0,
                            InputPhase::Move,
                            x,
                            y,
                            0,
                        )));
                    }
                }
                Some(canvas::Action::capture())
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) if state.dragging => {
                state.dragging = false;
                state.last_pos = None;
                let local = cursor.position().map_or(Point::ORIGIN, |pos| {
                    Point::new(pos.x - bounds.x, pos.y - bounds.y)
                });
                let (x, y) = map_point_to_cmu(local, bounds.size());
                if let Ok(mut inj) = self.injector.lock() {
                    inj.send_inject(SimInject::Input(MzdInputEvent::touch(
                        0,
                        0,
                        InputPhase::Up,
                        x,
                        y,
                        0,
                    )));
                }
                Some(canvas::Action::capture())
            }
            mouse::Event::WheelScrolled { delta } if cursor.is_over(bounds) => {
                let steps = accumulate_scroll_steps(&mut state.scroll_accum, delta);
                if steps != 0
                    && let Ok(mut inj) = self.injector.lock()
                {
                    inj.send_inject(SimInject::Input(MzdInputEvent::rotary(
                        0,
                        RotaryId::Commander,
                        steps,
                        0,
                    )));
                }
                Some(canvas::Action::capture())
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        _renderer: &Renderer,
        _theme: &Theme,
        _bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        Vec::new()
    }

    fn mouse_interaction(
        &self,
        state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if state.dragging {
            mouse::Interaction::Grabbing
        } else if cursor.is_over(bounds) {
            mouse::Interaction::Crosshair
        } else {
            mouse::Interaction::default()
        }
    }
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    FrameDrawn,
    SystemTheme(Mode),
    KeyEvent(keyboard::Event),
    CommanderScroll(ScrollDelta),
    VolumeScroll(ScrollDelta),
    CommanderRotary(i16),
    VolumeRotary(i16),
    ButtonTap(CarKey, &'static str),
    MuteTap,
    SetReverse(bool),
    ToggleReverse,
    SetNight(bool),
    ToggleNight,
    SetAcc(bool),
    ToggleAcc,
    CycleCamera,
    SetSteering(i32),
    ResetSteering,
    RestartGuest,
    SaveLogs,
    SaveScreenshot,
    SaveBenchScreenshot,
    BenchScreenshotCaptured(window::Screenshot),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToastTone {
    Success,
    Info,
    Alert,
}

struct MzdVmGui {
    run_dir: PathBuf,
    guest_id: String,
    boot_at: Instant,
    guest_controller: Option<Arc<Mutex<GuestController>>>,
    has_managed_guest: bool,
    guest_state: GuestProcessState,
    prev_acc_on: bool,
    injector: Arc<Mutex<FastInjector>>,
    state_reader: Option<StateShmReader>,
    display_reader: Option<DisplayShmHost>,
    screen_xrgb: Vec<u32>,
    rgba_pool: RgbaBufferPool,
    display_handle: image::Handle,
    last_frame_key: Option<FrameCacheKey>,
    last_source: FrameSource,
    fps_meter: FpsMeter,
    displayed_fps: u32,
    hud_fps: u32,
    hud_source: FrameSource,
    hud_state_seq: u32,
    last_hud_sync: Instant,
    hud_dirty: bool,
    snap: MzdStateShm,
    healthy: bool,
    healthy_poll_counter: u8,
    cmd_scroll_accum: f32,
    vol_scroll_accum: f32,
    shot_counter: u32,
    log_counter: u32,
    bench_shot_counter: u32,
    pending_bench_shot: bool,
    ui_events: VecDeque<String>,
    toast: Option<(String, ToastTone, Instant)>,
    next_wake_ms: Arc<AtomicU64>,
    env_light_override: Option<bool>,
    is_light: bool,
}

impl MzdVmGui {
    fn boot(
        run_dir: PathBuf,
        guest_id: String,
        guest_controller: Option<Arc<Mutex<GuestController>>>,
    ) -> (Self, Task<Message>) {
        let boot_at = Instant::now();
        let state_path = endpoint_path(&run_dir, STATE_SHM_FILE);
        let disp_path = endpoint_path(&run_dir, DISPLAY_SHM_FILE);
        let state_reader = StateShmReader::open(&state_path).ok();
        let display_reader = DisplayShmHost::open_readonly(&disp_path).ok();
        let snap = state_reader
            .as_ref()
            .and_then(StateShmReader::try_read)
            .unwrap_or_else(|| read_state_or_default(&run_dir));
        let (has_managed_guest, guest_state) = match guest_controller.as_ref() {
            Some(ctrl) => ctrl
                .lock()
                .map(|mut g| (g.is_managed(), g.poll_state()))
                .unwrap_or((false, GuestProcessState::Standalone)),
            None => (false, GuestProcessState::Standalone),
        };
        let healthy = guest_state.exit_code().is_none() && check_healthy_file(&run_dir);
        let mut screen_xrgb = vec![0u32; CMU_W * CMU_H];
        let source = if !snap.is_drm_failover()
            && let Some(code) = guest_state.exit_code()
        {
            render_stopped_screen(&mut screen_xrgb, &snap, code);
            FrameSource::Stopped
        } else {
            compose_from_snapshot(&run_dir, display_reader.as_ref(), &snap, &mut screen_xrgb)
        };
        let disp_seq = display_reader
            .as_ref()
            .map_or(0, DisplayShmHost::current_seq);
        let mut rgba_pool = RgbaBufferPool::new();
        let rgba_bytes = rgba_pool.encode_xrgb(&screen_xrgb);
        let display_handle = image::Handle::from_rgba(CMU_W as u32, CMU_H as u32, rgba_bytes);
        let last_frame_key = Some(FrameCacheKey::from_state(disp_seq, &snap, guest_state));
        let env_light_override = resolve_env_theme_override();
        let is_light = env_light_override.unwrap_or(false);
        let mut ui_events = VecDeque::with_capacity(MAX_UI_LOG_ENTRIES);
        ui_events.push_back(format!(
            "[       0ms] [gui] booted (guest={}, state={})",
            guest_id,
            guest_state.describe()
        ));

        let app = Self {
            injector: Arc::new(Mutex::new(FastInjector::new(&run_dir))),
            run_dir,
            guest_id,
            boot_at,
            guest_controller,
            has_managed_guest,
            guest_state,
            prev_acc_on: snap.is_acc_on(),
            state_reader,
            display_reader,
            screen_xrgb,
            rgba_pool,
            display_handle,
            last_frame_key,
            last_source: source,
            fps_meter: FpsMeter::new(),
            displayed_fps: 0,
            hud_fps: 0,
            hud_source: source,
            hud_state_seq: snap.seq,
            last_hud_sync: boot_at,
            hud_dirty: false,
            snap,
            healthy,
            healthy_poll_counter: 0,
            cmd_scroll_accum: 0.0,
            vol_scroll_accum: 0.0,
            shot_counter: 0,
            log_counter: 0,
            bench_shot_counter: 0,
            pending_bench_shot: false,
            ui_events,
            toast: None,
            next_wake_ms: Arc::new(AtomicU64::new(0)),
            env_light_override,
            is_light,
        };
        let init_theme = if env_light_override.is_some() {
            Task::none()
        } else {
            iced::system::theme().map(Message::SystemTheme)
        };
        (app, init_theme)
    }

    fn tokens(&self) -> NativeTokens {
        NativeTokens::for_mode(self.is_light)
    }

    fn theme(&self) -> Theme {
        adwaita_theme(self.is_light)
    }

    fn send_inject(&self, inj: SimInject) {
        if let Ok(mut guard) = self.injector.lock() {
            guard.send_inject(inj);
        }
    }

    fn tap_button(&self, key: CarKey) {
        if let Ok(mut guard) = self.injector.lock() {
            guard.tap_button(key);
        }
    }

    /// Schedule the single earliest deadline (in monotonic ms since `boot_at`) when the UI needs
    /// a timer wakeup (toast expiration, coalesced HUD flush, or FPS decay to `0`). Stores `0`
    /// when completely idle so `shm_watch_stream` never triggers redundant redraws.
    fn sync_next_wake(&self) {
        let mut earliest: Option<Instant> = None;
        let mut push_deadline = |deadline: Instant| {
            earliest = Some(earliest.map_or(deadline, |cur| cur.min(deadline)));
        };
        if let Some((_, _, at)) = self.toast {
            push_deadline(at + TOAST_DURATION);
        }
        if self.hud_dirty {
            push_deadline(self.last_hud_sync + HUD_COALESCE_INTERVAL);
        }
        if (self.displayed_fps > 0 || self.hud_fps > 0)
            && let Some(newest) = self.fps_meter.newest()
        {
            push_deadline(newest + FPS_DECAY_DELAY);
        }
        let wake_ms = earliest.map_or(0, |d| {
            let rel = d.saturating_duration_since(self.boot_at).as_millis();
            (rel.min(u128::from(u64::MAX)) as u64).max(1)
        });
        self.next_wake_ms.store(wake_ms, Ordering::Release);
    }

    fn sync_hud_counters(&mut self, now: Instant, force: bool) {
        let source_kind_changed =
            std::mem::discriminant(&self.hud_source) != std::mem::discriminant(&self.last_source);
        let values_differ = self.hud_fps != self.displayed_fps
            || self.hud_source != self.last_source
            || self.hud_state_seq != self.snap.seq;
        if force
            || source_kind_changed
            || now.saturating_duration_since(self.last_hud_sync) >= HUD_COALESCE_INTERVAL
        {
            self.hud_fps = self.displayed_fps;
            self.hud_source = self.last_source;
            self.hud_state_seq = self.snap.seq;
            self.last_hud_sync = now;
            self.hud_dirty = false;
        } else if values_differ {
            self.hud_dirty = true;
        }
    }

    fn record_display_frame(&mut self, now: Instant, key: FrameCacheKey, source: FrameSource) {
        self.last_source = source;
        let rgba_bytes = self.rgba_pool.encode_xrgb(&self.screen_xrgb);
        self.display_handle = image::Handle::from_rgba(CMU_W as u32, CMU_H as u32, rgba_bytes);
        self.last_frame_key = Some(key);
        self.displayed_fps = self.fps_meter.record(now);
    }

    fn title(&self) -> String {
        format!("Mazda Connect Gen-1 Simulator — {}", self.guest_id)
    }

    fn set_toast(&mut self, msg: impl Into<String>, tone: ToastTone) {
        self.toast = Some((msg.into(), tone, Instant::now()));
        self.sync_next_wake();
    }

    fn log_ui_event(&mut self, msg: impl AsRef<str>) {
        let elapsed_ms = Instant::now()
            .saturating_duration_since(self.boot_at)
            .as_millis();
        if self.ui_events.len() >= MAX_UI_LOG_ENTRIES {
            self.ui_events.pop_front();
        }
        self.ui_events
            .push_back(format!("[{elapsed_ms:>8}ms] [gui] {}", msg.as_ref()));
    }

    fn poll_guest_state(&self) -> GuestProcessState {
        match self.guest_controller.as_ref() {
            Some(ctrl) => ctrl
                .lock()
                .map(|mut g| g.poll_state())
                .unwrap_or(self.guest_state),
            None => GuestProcessState::Standalone,
        }
    }

    fn restart_guest(&mut self, reason: &str, auto_triggered: bool) {
        if !self.has_managed_guest {
            self.set_toast("No managed OS configured to restart", ToastTone::Info);
            return;
        }
        if !self.snap.is_acc_on() {
            self.send_inject(SimInject::Acc {
                on: true,
                ignition: IgnitionState::Run,
            });
            self.prev_acc_on = true;
        }
        let res = self
            .guest_controller
            .as_ref()
            .ok_or_else(|| "guest controller unavailable".to_string())
            .and_then(|ctrl| {
                ctrl.lock()
                    .map_err(|_| "guest controller mutex poisoned".to_string())
                    .and_then(|mut g| g.restart())
            });
        match res {
            Ok(new_state) => {
                self.guest_state = new_state;
                self.healthy = false;
                self.last_frame_key = None;
                self.log_ui_event(format!(
                    "restarted OS ({reason}) -> {}",
                    new_state.describe()
                ));
                self.set_toast(
                    if auto_triggered {
                        "ACC on — restarting OS"
                    } else {
                        "Restarting OS..."
                    },
                    ToastTone::Success,
                );
                self.poll_shm_and_refresh_display();
            }
            Err(e) => {
                self.log_ui_event(format!("restart OS ({reason}) failed: {e}"));
                eprintln!("mzd-vm: restart OS failed: {e}");
                self.set_toast("Restart OS failed", ToastTone::Alert);
            }
        }
    }

    fn poll_shm_and_refresh_display(&mut self) {
        let now = Instant::now();
        if let Ok(mut guard) = self.injector.lock() {
            guard.drain();
        }

        if self.state_reader.is_none() {
            let p = endpoint_path(&self.run_dir, STATE_SHM_FILE);
            self.state_reader = StateShmReader::open(&p).ok();
        }
        if self.display_reader.is_none() {
            let p = endpoint_path(&self.run_dir, DISPLAY_SHM_FILE);
            self.display_reader = DisplayShmHost::open_readonly(&p).ok();
        }

        let snap = self
            .state_reader
            .as_ref()
            .and_then(StateShmReader::try_read)
            .unwrap_or_else(|| read_state_or_default(&self.run_dir));
        let acc_turned_on = !self.prev_acc_on && snap.is_acc_on();
        self.prev_acc_on = snap.is_acc_on();
        self.snap = snap;

        let polled_guest = self.poll_guest_state();
        if polled_guest != self.guest_state {
            self.guest_state = polled_guest;
            self.log_ui_event(format!("guest -> {}", polled_guest.describe()));
            if polled_guest.exit_code().is_some() {
                self.healthy = false;
            }
        }

        if acc_turned_on && self.has_managed_guest && self.guest_state.exit_code().is_some() {
            self.restart_guest("ACC On", true);
            return;
        }

        self.healthy_poll_counter = self.healthy_poll_counter.wrapping_add(1);
        if self.guest_state.exit_code().is_some() {
            self.healthy = false;
        } else if !self.healthy || self.healthy_poll_counter.is_multiple_of(15) {
            self.healthy =
                snap.has_flag(MzdFlags::GUEST_READY) || check_healthy_file(&self.run_dir);
        }

        if let Some((_, _, at)) = self.toast
            && now.saturating_duration_since(at) >= TOAST_DURATION
        {
            self.toast = None;
        }

        let disp_seq = self
            .display_reader
            .as_ref()
            .map_or(0, DisplayShmHost::current_seq);
        let key = FrameCacheKey::from_state(disp_seq, &snap, self.guest_state);
        if self.last_frame_key != Some(key) {
            let source = if !snap.is_drm_failover()
                && let Some(code) = self.guest_state.exit_code()
            {
                render_stopped_screen(&mut self.screen_xrgb, &snap, code);
                FrameSource::Stopped
            } else {
                compose_from_snapshot(
                    &self.run_dir,
                    self.display_reader.as_ref(),
                    &snap,
                    &mut self.screen_xrgb,
                )
            };
            self.record_display_frame(now, key, source);
        } else {
            self.displayed_fps = self.fps_meter.prune(now);
        }
        self.sync_hud_counters(now, false);
        self.sync_next_wake();
    }

    fn save_diagnostic_logs(&mut self) {
        self.log_counter = self.log_counter.saturating_add(1);
        let disp_seq = self
            .display_reader
            .as_ref()
            .map_or(0, DisplayShmHost::current_seq);
        self.log_ui_event("saving diagnostic log");
        let ui_events: Vec<String> = self.ui_events.iter().cloned().collect();
        let ctx = DiagnosticLogContext {
            run_dir: &self.run_dir,
            guest_id: &self.guest_id,
            guest_state: self.guest_state,
            healthy: self.healthy,
            frame_source: self.last_source,
            display_seq: disp_seq,
            measured_fps: self.displayed_fps,
            snap: &self.snap,
            ui_events: &ui_events,
        };
        match dump_diagnostic_log(&ctx, self.log_counter) {
            Ok(out_path) => {
                let name = out_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("mzd-vm-diag.log");
                eprintln!("mzd-vm: saved diagnostic log -> {}", out_path.display());
                self.set_toast(format!("Saved {name}"), ToastTone::Success);
            }
            Err(e) => {
                eprintln!("mzd-vm: save logs failed: {e}");
                self.set_toast("Save logs failed", ToastTone::Alert);
            }
        }
    }

    fn save_hotkey_screenshot(&mut self) {
        self.shot_counter += 1;
        let out_path = self
            .run_dir
            .join(format!("screenshot-{:03}.png", self.shot_counter));
        let res = if !self.snap.is_drm_failover()
            && let Some(code) = self.guest_state.exit_code()
        {
            let mut fb = vec![0u32; CMU_W * CMU_H];
            render_stopped_screen(&mut fb, &self.snap, code);
            crate::png::write_xrgb_png(&out_path, CMU_W as u32, CMU_H as u32, &fb)
                .map(|()| FrameSource::Stopped)
        } else {
            capture_screenshot(&self.run_dir, self.display_reader.as_ref(), &out_path)
        };
        match res {
            Ok(src) => {
                eprintln!(
                    "mzd-vm: saved 800x480 PNG -> {} (source={})",
                    out_path.display(),
                    src.label()
                );
                self.log_ui_event(format!(
                    "saved screenshot-{:03}.png ({})",
                    self.shot_counter,
                    src.label()
                ));
                self.set_toast(
                    format!("Saved screenshot-{:03}.png", self.shot_counter),
                    ToastTone::Success,
                );
            }
            Err(e) => {
                eprintln!("mzd-vm: screenshot failed: {e}");
                self.set_toast("Screenshot failed", ToastTone::Alert);
            }
        }
    }

    fn apply_reverse(&mut self, engaged: bool) {
        self.send_inject(SimInject::Reverse {
            engaged,
            source: ReverseSource::Sim,
        });
        self.log_ui_event(if engaged { "Reverse on" } else { "Reverse off" });
        self.set_toast(
            if engaged {
                "Reverse engaged (FMVSS 111)"
            } else {
                "Reverse disengaged"
            },
            if engaged {
                ToastTone::Alert
            } else {
                ToastTone::Info
            },
        );
    }

    fn apply_night(&mut self, night_mode: bool) {
        self.send_inject(SimInject::Illumination {
            night_mode,
            dimmer_level: if night_mode { 30 } else { 80 },
        });
        self.set_toast(
            if night_mode {
                "Illumination set to Night (30%)"
            } else {
                "Illumination set to Day (80%)"
            },
            ToastTone::Info,
        );
    }

    fn apply_acc(&mut self, on: bool) {
        self.send_inject(SimInject::Acc {
            on,
            ignition: if on {
                IgnitionState::Run
            } else {
                IgnitionState::Off
            },
        });
        self.log_ui_event(if on {
            "ACC ignition on"
        } else {
            "ACC ignition off"
        });
        if on && self.has_managed_guest && self.poll_guest_state().exit_code().is_some() {
            self.prev_acc_on = true;
            self.restart_guest("ACC On", true);
            return;
        }
        self.set_toast(
            if on {
                "ACC ignition on"
            } else {
                "ACC ignition off (quiescing)"
            },
            if on {
                ToastTone::Success
            } else {
                ToastTone::Alert
            },
        );
    }

    fn cycle_camera_signal(&mut self) {
        let next = match self.snap.camera_sig_state {
            0 => CameraSignalState::Locked,
            2 => CameraSignalState::NoSignal,
            _ => CameraSignalState::Unknown,
        };
        self.send_inject(SimInject::CameraSignal {
            signal: next,
            standard: VideoStandard::Ntsc,
            power_good: next == CameraSignalState::Locked,
        });
        match next {
            CameraSignalState::Locked => self.set_toast("Camera signal locked", ToastTone::Success),
            CameraSignalState::NoSignal => self.set_toast("Camera signal lost", ToastTone::Alert),
            CameraSignalState::Unknown => {
                self.set_toast("Camera signal set to Auto", ToastTone::Info)
            }
        }
    }

    fn set_steering_deg(&mut self, deg: i32) {
        let clamped = deg.clamp(-45, 45);
        let cur_deg = (f32::from(self.snap.steering_deg_x10) * 0.1)
            .round()
            .clamp(-45.0, 45.0) as i32;
        if clamped == cur_deg {
            return;
        }
        let steer_x10 = (clamped * 10) as i16;
        self.snap.steering_deg_x10 = steer_x10;
        let gear = VehicleGear::try_from(self.snap.gear).unwrap_or(VehicleGear::Park);
        self.send_inject(SimInject::Vehicle {
            speed_kph_x10: self.snap.speed_kph_x10,
            steering_deg_x10: steer_x10,
            gear,
            parking_brake: self.snap.has_flag(MzdFlags::PARKING_BRAKE),
        });
        // Optimistically update the Reverse Camera HUD right on the drag frame so dragging the
        // Steering slider tracks at 60 fps and skips duplicate recomposition when state.shm echoes.
        if self.snap.is_drm_failover() {
            let now = Instant::now();
            let key = FrameCacheKey::from_state(0, &self.snap, self.guest_state);
            if self.last_frame_key != Some(key) {
                let source = compose_from_snapshot(
                    &self.run_dir,
                    self.display_reader.as_ref(),
                    &self.snap,
                    &mut self.screen_xrgb,
                );
                self.record_display_frame(now, key, source);
                self.sync_hud_counters(now, false);
                self.sync_next_wake();
            }
        }
    }

    fn send_commander_rotary(&mut self, delta: i16) {
        if delta == 0 {
            return;
        }
        self.send_inject(SimInject::Input(MzdInputEvent::rotary(
            0,
            RotaryId::Commander,
            delta,
            0,
        )));
    }

    fn send_volume_rotary(&mut self, delta: i16) {
        if delta == 0 {
            return;
        }
        self.send_inject(SimInject::Input(MzdInputEvent::rotary(
            0,
            RotaryId::Volume,
            delta,
            0,
        )));
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tick => {
                if !self.pending_bench_shot {
                    self.poll_shm_and_refresh_display();
                }
            }
            Message::FrameDrawn => {
                if self.pending_bench_shot {
                    self.pending_bench_shot = false;
                    return window::oldest()
                        .then(|id| id.map_or_else(Task::none, window::screenshot))
                        .map(Message::BenchScreenshotCaptured);
                }
            }
            Message::SystemTheme(mode) => {
                if self.env_light_override.is_none() {
                    self.is_light = matches!(mode, Mode::Light);
                }
            }
            Message::KeyEvent(ev) => {
                if let Some(mapped) = map_keyboard_shortcut(&ev) {
                    return self.update(mapped);
                }
            }
            Message::CommanderScroll(delta) => {
                let steps = accumulate_scroll_steps(&mut self.cmd_scroll_accum, delta);
                self.send_commander_rotary(steps);
            }
            Message::VolumeScroll(delta) => {
                let steps = accumulate_scroll_steps(&mut self.vol_scroll_accum, delta);
                self.send_volume_rotary(steps);
            }
            Message::CommanderRotary(delta) => self.send_commander_rotary(delta),
            Message::VolumeRotary(delta) => self.send_volume_rotary(delta),
            Message::ButtonTap(key, label) => {
                self.tap_button(key);
                self.set_toast(label, ToastTone::Info);
            }
            Message::MuteTap => {
                self.tap_button(CarKey::SwcMute);
                self.set_toast("Toggled audio mute", ToastTone::Info);
            }
            Message::SetReverse(engaged) => self.apply_reverse(engaged),
            Message::ToggleReverse => self.apply_reverse(!self.snap.is_reverse()),
            Message::SetNight(night) => self.apply_night(night),
            Message::ToggleNight => self.apply_night(!self.snap.is_night_mode()),
            Message::SetAcc(on) => self.apply_acc(on),
            Message::ToggleAcc => self.apply_acc(!self.snap.is_acc_on()),
            Message::CycleCamera => self.cycle_camera_signal(),
            Message::SetSteering(deg) => self.set_steering_deg(deg),
            Message::ResetSteering => {
                self.set_steering_deg(0);
                self.set_toast("Steering centered (0°)", ToastTone::Info);
            }
            Message::RestartGuest => self.restart_guest("Restart OS button", false),
            Message::SaveLogs => self.save_diagnostic_logs(),
            Message::SaveScreenshot => self.save_hotkey_screenshot(),
            Message::SaveBenchScreenshot => {
                self.sync_hud_counters(Instant::now(), true);
                self.pending_bench_shot = true;
            }
            Message::BenchScreenshotCaptured(shot) => {
                self.bench_shot_counter += 1;
                let out_path = self
                    .run_dir
                    .join(format!("bench-{:03}.png", self.bench_shot_counter));
                let xrgb = rgba_to_xrgb(&shot.rgba);
                match crate::png::write_xrgb_png(
                    &out_path,
                    shot.size.width,
                    shot.size.height,
                    &xrgb,
                ) {
                    Ok(()) => {
                        eprintln!(
                            "mzd-vm: saved {}x{} HiDPI bench PNG -> {}",
                            shot.size.width,
                            shot.size.height,
                            out_path.display()
                        );
                        self.set_toast(
                            format!("Saved bench-{:03}.png", self.bench_shot_counter),
                            ToastTone::Success,
                        );
                    }
                    Err(e) => {
                        eprintln!("mzd-vm: bench screenshot failed: {e}");
                        self.set_toast("Bench screenshot failed", ToastTone::Alert);
                    }
                }
            }
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            shm_watch_subscription(
                self.run_dir.clone(),
                self.boot_at,
                Arc::clone(&self.next_wake_ms),
                self.guest_controller.clone(),
            ),
            keyboard::listen().map(Message::KeyEvent),
            iced::system::theme_changes().map(Message::SystemTheme),
        ];
        if self.pending_bench_shot {
            subs.push(window::frames().map(|_| Message::FrameDrawn));
        }
        Subscription::batch(subs)
    }

    fn view(&self) -> Element<'_, Message> {
        let tok = self.tokens();

        let left_col = column![
            self.view_display_viewport(tok),
            self.view_telemetry_card(tok)
        ]
        .spacing(12)
        .width(Length::Fixed(LEFT_COL_W))
        .height(Length::Fixed(BODY_H));

        let sidebar = column![
            self.view_commander_group(tok),
            self.view_audio_group(tok),
            self.view_vehicle_group(tok),
        ]
        .spacing(12)
        .width(Length::Fixed(SIDEBAR_W))
        .height(Length::Fixed(BODY_H));

        let body = container(
            row![left_col, sidebar]
                .spacing(16)
                .align_y(Alignment::Start),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .padding(16);

        let root = column![
            self.view_headerbar(tok),
            rule::horizontal(1).style(hairline_rule_style(tok.divider)),
            body,
        ];

        container(root)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(window_canvas_style(tok))
            .into()
    }

    fn view_headerbar(&self, tok: NativeTokens) -> Element<'_, Message> {
        let (src_label, src_fg, src_bg) = match self.hud_source {
            FrameSource::Guest(seq) => (
                format!("Frame #{}", guest_frame_number(seq)),
                tok.text_muted,
                tok.pill_neutral_bg,
            ),
            FrameSource::ReverseFailover => {
                ("Backup Cam".to_string(), tok.danger_fg, tok.danger_bg)
            }
            FrameSource::BootPrompt => (
                "USB Boot Prompt".to_string(),
                tok.warning_fg,
                tok.warning_bg,
            ),
            FrameSource::Waiting => ("Standby".to_string(), tok.text_muted, tok.pill_neutral_bg),
            FrameSource::Stopped => (
                if self.snap.is_acc_on() {
                    "Offline".to_string()
                } else {
                    "ACC Off".to_string()
                },
                tok.text_muted,
                tok.pill_neutral_bg,
            ),
        };

        let (fps_fg, fps_bg) = if self.hud_fps >= 50 {
            (tok.success_fg, tok.success_bg)
        } else if self.hud_fps > 0 {
            (tok.text, tok.pill_neutral_bg)
        } else {
            (tok.text_muted, tok.pill_neutral_bg)
        };
        let fps_pill = container(
            text(format!("{} fps", self.hud_fps))
                .size(11.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(fps_fg),
        )
        .width(Length::Fixed(62.0))
        .align_x(iced::alignment::Horizontal::Center)
        .padding(Padding::from([4.0, 8.0]))
        .style(status_pill_style(fps_bg));

        let (health_label, health_fg, health_bg) = if let Some(code) = self.guest_state.exit_code()
        {
            if code != 0 && self.snap.is_acc_on() {
                ("Stopped", tok.danger_fg, tok.danger_bg)
            } else {
                ("Stopped", tok.text_muted, tok.pill_neutral_bg)
            }
        } else if self.healthy {
            ("Healthy", tok.success_fg, tok.success_bg)
        } else {
            ("Booting", tok.warning_fg, tok.warning_bg)
        };

        let logs_btn = button(
            text("Save Logs")
                .size(12.5)
                .font(FONT_MEDIUM)
                .wrapping(text::Wrapping::None)
                .height(Length::Fill)
                .center(),
        )
        .height(Length::Fixed(30.0))
        .padding(Padding::from([0.0, 12.0]))
        .style(adw_button_style(tok))
        .on_press(Message::SaveLogs);

        let save_btn = button(
            text("Save PNG")
                .size(12.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .height(Length::Fill)
                .center(),
        )
        .height(Length::Fixed(30.0))
        .padding(Padding::from([0.0, 14.0]))
        .style(adw_suggested_button_style(tok))
        .on_press(Message::SaveScreenshot);

        let mut header_row = row![
            text("Mazda Connect Gen-1")
                .size(14.0)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(tok.text),
            text(format!("800×480  ·  {}", self.guest_id))
                .size(12.5)
                .font(FONT_REGULAR)
                .wrapping(text::Wrapping::None)
                .color(tok.text_muted),
            space::horizontal(),
            fps_pill,
            status_pill(src_label, src_fg, src_bg),
            status_pill(health_label.to_string(), health_fg, health_bg),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if self.has_managed_guest {
            let restart_btn = button(
                text("Restart OS")
                    .size(12.5)
                    .font(FONT_MEDIUM)
                    .wrapping(text::Wrapping::None)
                    .height(Length::Fill)
                    .center(),
            )
            .height(Length::Fixed(30.0))
            .padding(Padding::from([0.0, 12.0]))
            .style(adw_button_style(tok))
            .on_press(Message::RestartGuest);
            header_row = header_row.push(restart_btn);
        }

        header_row = header_row.push(logs_btn).push(save_btn);

        container(header_row)
            .width(Length::Fill)
            .height(Length::Fixed(HEADER_H))
            .padding(Padding::from([0.0, 16.0]))
            .align_y(iced::alignment::Vertical::Center)
            .style(headerbar_style(tok))
            .into()
    }

    fn view_display_viewport(&self, tok: NativeTokens) -> Element<'_, Message> {
        let screen_img = image(&self.display_handle)
            .width(Length::Fixed(DISPLAY_W))
            .height(Length::Fixed(DISPLAY_H))
            .content_fit(ContentFit::Fill)
            .filter_method(DISPLAY_FILTER);

        let touch_overlay = canvas(ScreenTouchOverlay {
            injector: Arc::clone(&self.injector),
        })
        .width(Length::Fixed(DISPLAY_W))
        .height(Length::Fixed(DISPLAY_H));

        container(stack![screen_img, touch_overlay])
            .padding(DISPLAY_BEZEL_PAD)
            .style(screen_frame_style(tok))
            .into()
    }

    fn view_telemetry_card(&self, tok: NativeTokens) -> Element<'_, Message> {
        let gear_str = match self.snap.gear {
            1 => "Park",
            2 => "Reverse",
            3 => "Neutral",
            4 => "Drive",
            5 => "Low",
            _ => "Unknown",
        };
        let gear_col = match self.snap.gear {
            2 => tok.danger_fg,
            4 => tok.success_fg,
            _ => tok.text,
        };

        let muted = self.snap.has_flag(MzdFlags::MUTED);
        let vol_str = if muted {
            format!("Muted ({})", self.snap.volume)
        } else {
            format!("{}/{}", self.snap.volume, self.snap.max_volume)
        };
        let vol_col = if muted { tok.text_muted } else { tok.text };

        let batt_col = if self.snap.battery_mv > 0 && self.snap.battery_mv < 11_500 {
            tok.warning_fg
        } else {
            tok.text
        };

        let telemetry_row = row![
            stat_item("Gear", gear_str.to_string(), gear_col, tok.text_muted),
            text("·").size(12.0).color(tok.text_muted),
            stat_item(
                "Speed",
                format!("{:.1} km/h", self.snap.speed_kph()),
                tok.text,
                tok.text_muted,
            ),
            text("·").size(12.0).color(tok.text_muted),
            stat_item("Volume", vol_str, vol_col, tok.text_muted),
            text("·").size(12.0).color(tok.text_muted),
            stat_item(
                "Backlight",
                format!("{}%", self.snap.backlight_pct),
                tok.text,
                tok.text_muted,
            ),
            text("·").size(12.0).color(tok.text_muted),
            stat_item(
                "Battery",
                format!("{:.1} V", f32::from(self.snap.battery_mv) / 1000.0),
                batt_col,
                tok.text_muted,
            ),
            text("·").size(12.0).color(tok.text_muted),
            text(if self.snap.has_flag(MzdFlags::BOSE_AMP) {
                "Bose"
            } else {
                "Standard"
            })
            .size(12.0)
            .font(FONT_MEDIUM)
            .color(tok.text_muted),
            space::horizontal(),
            text(format!("State #{}", self.hud_state_seq))
                .size(12.0)
                .font(FONT_REGULAR)
                .color(tok.text_muted),
        ]
        .spacing(7)
        .align_y(Alignment::Center);

        let footer_row: Element<'_, Message> = if let Some((ref msg, tone, _at)) = self.toast {
            let col = match tone {
                ToastTone::Success => tok.success_fg,
                ToastTone::Info => tok.accent,
                ToastTone::Alert => tok.danger_fg,
            };
            text(msg)
                .size(12.0)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(col)
                .into()
        } else {
            text("Shortcuts: S PNG · L Logs · R Reverse · N Night · A ACC · M Mute · Arrows/Enter Commander · Esc/Bksp Back · [ ] Dial · -/+ Volume")
                .size(11.5)
                .font(FONT_REGULAR)
                .wrapping(text::Wrapping::None)
                .color(tok.text_muted)
                .into()
        };

        container(column![telemetry_row, footer_row].spacing(6))
            .width(Length::Fixed(LEFT_COL_W))
            .height(Length::Fixed(62.0))
            .padding(Padding::from([9.0, 14.0]))
            .style(group_card_style(tok))
            .into()
    }

    fn view_commander_group(&self, tok: NativeTokens) -> Element<'_, Message> {
        let heading = row![
            text("Commander")
                .size(12.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(tok.text),
            space::horizontal(),
            text("Scroll or Arrows")
                .size(11.5)
                .wrapping(text::Wrapping::None)
                .color(tok.text_muted),
        ]
        .padding(Padding::from([0.0, 4.0]))
        .align_y(Alignment::Center);

        let dpad_row1 = row![
            adw_btn("CCW", Message::CommanderRotary(-1), tok),
            adw_btn(
                "↑",
                Message::ButtonTap(CarKey::CommanderUp, "Commander Up"),
                tok,
            ),
            adw_btn("CW", Message::CommanderRotary(1), tok),
        ]
        .spacing(6);

        let dpad_row2 = row![
            adw_btn(
                "←",
                Message::ButtonTap(CarKey::CommanderLeft, "Commander Left"),
                tok,
            ),
            button(
                text("OK")
                    .size(12.5)
                    .font(FONT_SEMIBOLD)
                    .wrapping(text::Wrapping::None)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center(),
            )
            .width(Length::Fill)
            .height(Length::Fixed(31.0))
            .padding(0)
            .style(adw_suggested_button_style(tok))
            .on_press(Message::ButtonTap(CarKey::CommanderPush, "Commander Push")),
            adw_btn(
                "→",
                Message::ButtonTap(CarKey::CommanderRight, "Commander Right"),
                tok,
            ),
        ]
        .spacing(6);

        let dpad_row3 = row![
            adw_btn(
                "Back",
                Message::ButtonTap(CarKey::Back, "Back pressed"),
                tok,
            ),
            adw_btn(
                "↓",
                Message::ButtonTap(CarKey::CommanderDown, "Commander Down"),
                tok,
            ),
            adw_btn(
                "Home",
                Message::ButtonTap(CarKey::Home, "Home pressed"),
                tok,
            ),
        ]
        .spacing(6);

        let shortcuts = row![
            adw_btn("Nav", Message::ButtonTap(CarKey::Nav, "Nav pressed"), tok),
            adw_btn(
                "Music",
                Message::ButtonTap(CarKey::Music, "Music pressed"),
                tok,
            ),
            adw_btn(
                "Favorites",
                Message::ButtonTap(CarKey::Favorites, "Favorites pressed"),
                tok,
            ),
        ]
        .spacing(6);

        let card = container(
            column![
                dpad_row1,
                dpad_row2,
                dpad_row3,
                rule::horizontal(1).style(hairline_rule_style(tok.divider)),
                shortcuts,
            ]
            .spacing(7),
        )
        .width(Length::Fixed(SIDEBAR_W))
        .padding(10)
        .style(group_card_style(tok));

        mouse_area(column![heading, card].spacing(6))
            .on_scroll(Message::CommanderScroll)
            .into()
    }

    fn view_audio_group(&self, tok: NativeTokens) -> Element<'_, Message> {
        let muted = self.snap.has_flag(MzdFlags::MUTED);
        let stream_name = match AudioStream::try_from(self.snap.active_stream) {
            Ok(AudioStream::Media) => "Media",
            Ok(AudioStream::Nav) => "Navigation",
            Ok(AudioStream::Voice) => "Voice",
            Ok(AudioStream::Call) => "Call",
            Ok(AudioStream::Chime) => "Chime",
            Err(_) => "Media",
        };
        let status_label = if muted {
            format!("{}/{} · Muted", self.snap.volume, self.snap.max_volume)
        } else {
            format!(
                "{}/{} · {stream_name}",
                self.snap.volume, self.snap.max_volume
            )
        };

        let heading = row![
            text("Audio")
                .size(12.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(tok.text),
            space::horizontal(),
            text(status_label)
                .size(12.0)
                .font(FONT_REGULAR)
                .wrapping(text::Wrapping::None)
                .color(tok.text_muted),
        ]
        .padding(Padding::from([0.0, 4.0]))
        .align_y(Alignment::Center);

        // Mazda UX Invariant #5: Mute uses calm neutral styling — never red.
        let bar_fill = if muted { tok.text_muted } else { tok.accent };
        let bar = progress_bar(
            0.0..=1.0,
            perceptual_volume_fill(self.snap.volume, self.snap.max_volume),
        )
        .girth(6.0)
        .style(adw_progress_style(tok.track_bg, bar_fill));

        let controls = row![
            adw_btn("−", Message::VolumeRotary(-1), tok),
            adw_btn(if muted { "Unmute" } else { "Mute" }, Message::MuteTap, tok),
            adw_btn("+", Message::VolumeRotary(1), tok),
        ]
        .spacing(6);

        let card = container(column![bar, controls].spacing(9))
            .width(Length::Fixed(SIDEBAR_W))
            .padding(10)
            .style(group_card_style(tok));

        mouse_area(column![heading, card].spacing(6))
            .on_scroll(Message::VolumeScroll)
            .into()
    }

    fn view_vehicle_group(&self, tok: NativeTokens) -> Element<'_, Message> {
        let rev_on = self.snap.is_reverse();
        let night_on = self.snap.is_night_mode();
        let acc_on = self.snap.is_acc_on();

        let heading = row![
            text("Vehicle")
                .size(12.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(tok.text),
            space::horizontal(),
            text(if rev_on { "Reverse Active" } else { "Ready" })
                .size(11.5)
                .font(if rev_on { FONT_SEMIBOLD } else { FONT_REGULAR })
                .wrapping(text::Wrapping::None)
                .color(if rev_on {
                    tok.danger_fg
                } else {
                    tok.text_muted
                }),
        ]
        .padding(Padding::from([0.0, 4.0]))
        .align_y(Alignment::Center);

        let rev_row = pref_switch_row(
            "Reverse (Gear R)",
            rev_on,
            tok.danger_btn_bg,
            tok,
            Message::SetReverse,
        );
        let night_row = pref_switch_row("Night Mode", night_on, tok.accent, tok, Message::SetNight);
        let acc_row = pref_switch_row(
            "ACC Ignition",
            acc_on,
            tok.success_btn_bg,
            tok,
            Message::SetAcc,
        );

        let cam_btn: Element<'_, Message> = match self.snap.camera_sig_state {
            2 => button(
                text("Locked")
                    .size(12.0)
                    .font(FONT_SEMIBOLD)
                    .wrapping(text::Wrapping::None),
            )
            .padding(Padding::from([4.0, 12.0]))
            .style(adw_tinted_button_style(
                tok.success_btn_bg,
                tok.success_btn_hover,
            ))
            .on_press(Message::CycleCamera)
            .into(),
            1 => button(
                text("No Signal")
                    .size(12.0)
                    .font(FONT_SEMIBOLD)
                    .wrapping(text::Wrapping::None),
            )
            .padding(Padding::from([4.0, 12.0]))
            .style(adw_tinted_button_style(
                tok.danger_btn_bg,
                tok.danger_btn_hover,
            ))
            .on_press(Message::CycleCamera)
            .into(),
            _ => button(
                text("Auto")
                    .size(12.0)
                    .font(FONT_MEDIUM)
                    .wrapping(text::Wrapping::None),
            )
            .padding(Padding::from([4.0, 12.0]))
            .style(adw_button_style(tok))
            .on_press(Message::CycleCamera)
            .into(),
        };

        let cam_row = container(
            row![
                text("Camera Signal")
                    .size(13.0)
                    .font(FONT_REGULAR)
                    .wrapping(text::Wrapping::None)
                    .color(tok.text),
                space::horizontal(),
                cam_btn,
            ]
            .align_y(Alignment::Center),
        )
        .padding(Padding::from([7.0, 12.0]));

        let steer_deg = (f32::from(self.snap.steering_deg_x10) * 0.1).round() as i32;
        let steer_deg = steer_deg.clamp(-45, 45);
        let steer_txt = if steer_deg == 0 {
            "0°".to_string()
        } else {
            format!("{steer_deg:+}°")
        };

        let mut steer_header = row![
            text("Steering")
                .size(13.0)
                .font(FONT_REGULAR)
                .wrapping(text::Wrapping::None)
                .color(tok.text),
            space::horizontal(),
            text(steer_txt)
                .size(12.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(if steer_deg == 0 { tok.text } else { tok.accent }),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if steer_deg != 0 {
            steer_header = steer_header.push(
                button(
                    text("Center")
                        .size(11.0)
                        .font(FONT_MEDIUM)
                        .wrapping(text::Wrapping::None),
                )
                .padding(Padding::from([2.0, 8.0]))
                .style(adw_button_style(tok))
                .on_press(Message::ResetSteering),
            );
        }

        let steer_slider = slider(-45..=45, steer_deg, Message::SetSteering)
            .step(1)
            .width(Length::Fill)
            .style(adw_slider_style(tok));

        let steer_row = container(column![steer_header, steer_slider].spacing(6))
            .padding(Padding::from([8.0, 12.0]));

        let card = container(column![
            rev_row,
            rule::horizontal(1).style(hairline_rule_style(tok.divider)),
            night_row,
            rule::horizontal(1).style(hairline_rule_style(tok.divider)),
            acc_row,
            rule::horizontal(1).style(hairline_rule_style(tok.divider)),
            cam_row,
            rule::horizontal(1).style(hairline_rule_style(tok.divider)),
            steer_row,
        ])
        .width(Length::Fixed(SIDEBAR_W))
        .style(group_card_style(tok));

        column![heading, card].spacing(6).into()
    }
}

fn status_pill<'a>(label: String, fg: Color, bg: Color) -> Element<'a, Message> {
    container(
        text(label)
            .size(11.5)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(fg),
    )
    .padding(Padding::from([4.0, 10.0]))
    .style(status_pill_style(bg))
    .into()
}

fn adw_btn<'a>(label: &'static str, msg: Message, tok: NativeTokens) -> Element<'a, Message> {
    button(
        text(label)
            .size(12.5)
            .font(FONT_MEDIUM)
            .wrapping(text::Wrapping::None)
            .width(Length::Fill)
            .height(Length::Fill)
            .center(),
    )
    .width(Length::Fill)
    .height(Length::Fixed(31.0))
    .padding(0)
    .style(adw_button_style(tok))
    .on_press(msg)
    .into()
}

fn pref_switch_row<'a>(
    label: &'static str,
    is_on: bool,
    on_color: Color,
    tok: NativeTokens,
    on_toggle: fn(bool) -> Message,
) -> Element<'a, Message> {
    container(
        row![
            text(label)
                .size(13.0)
                .font(FONT_REGULAR)
                .wrapping(text::Wrapping::None)
                .color(tok.text),
            space::horizontal(),
            toggler(is_on)
                .on_toggle(on_toggle)
                .size(20.0)
                .style(adw_switch_style(tok, on_color)),
        ]
        .align_y(Alignment::Center),
    )
    .padding(Padding::from([8.0, 12.0]))
    .into()
}

fn stat_item<'a>(
    label: &'static str,
    value: String,
    val_col: Color,
    muted_col: Color,
) -> Element<'a, Message> {
    row![
        text(label)
            .size(12.0)
            .font(FONT_REGULAR)
            .wrapping(text::Wrapping::None)
            .color(muted_col),
        text(value)
            .size(12.0)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .color(val_col),
    ]
    .spacing(4)
    .align_y(Alignment::Center)
    .into()
}

fn check_healthy_file(run_dir: &Path) -> bool {
    fs::symlink_metadata(run_dir.join("healthy"))
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn map_keyboard_shortcut(event: &keyboard::Event) -> Option<Message> {
    let keyboard::Event::KeyPressed {
        physical_key: key::Physical::Code(code),
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    // Preserve native OS shortcuts (Cmd+Q, Cmd+W, Ctrl+C, etc.).
    if modifiers.command() || modifiers.control() || modifiers.alt() {
        return None;
    }
    match code {
        key::Code::KeyS if modifiers.shift() => Some(Message::SaveBenchScreenshot),
        key::Code::KeyS => Some(Message::SaveScreenshot),
        key::Code::KeyL => Some(Message::SaveLogs),
        key::Code::KeyR => Some(Message::ToggleReverse),
        key::Code::KeyN => Some(Message::ToggleNight),
        key::Code::KeyA => Some(Message::ToggleAcc),
        key::Code::KeyH => Some(Message::ButtonTap(CarKey::Home, "Home pressed")),
        key::Code::KeyM => Some(Message::MuteTap),
        key::Code::Escape | key::Code::Backspace => {
            Some(Message::ButtonTap(CarKey::Back, "Back pressed"))
        }
        key::Code::Enter | key::Code::Space => {
            Some(Message::ButtonTap(CarKey::CommanderPush, "Commander Push"))
        }
        key::Code::ArrowUp => Some(Message::ButtonTap(CarKey::CommanderUp, "Commander Up")),
        key::Code::ArrowDown => Some(Message::ButtonTap(CarKey::CommanderDown, "Commander Down")),
        key::Code::ArrowLeft => Some(Message::ButtonTap(CarKey::CommanderLeft, "Commander Left")),
        key::Code::ArrowRight => Some(Message::ButtonTap(
            CarKey::CommanderRight,
            "Commander Right",
        )),
        key::Code::BracketLeft => Some(Message::CommanderRotary(-1)),
        key::Code::BracketRight => Some(Message::CommanderRotary(1)),
        key::Code::Minus => Some(Message::VolumeRotary(-1)),
        key::Code::Equal => Some(Message::VolumeRotary(1)),
        _ => None,
    }
}

struct ShmWatchConfig {
    run_dir: PathBuf,
    boot_at: Instant,
    next_wake_ms: Arc<AtomicU64>,
    guest_controller: Option<Arc<Mutex<GuestController>>>,
}

impl std::hash::Hash for ShmWatchConfig {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.run_dir.hash(state);
    }
}

fn shm_watch_subscription(
    run_dir: PathBuf,
    boot_at: Instant,
    next_wake_ms: Arc<AtomicU64>,
    guest_controller: Option<Arc<Mutex<GuestController>>>,
) -> Subscription<Message> {
    Subscription::run_with(
        ShmWatchConfig {
            run_dir,
            boot_at,
            next_wake_ms,
            guest_controller,
        },
        shm_watch_stream,
    )
}

/// Event-driven SHM watcher: checks lock-free `state.shm` / `display.shm` sequence counters
/// every 4 ms (~5 ns atomic loads -> zero beat-frequency jitter at 60 fps and near-0% idle CPU)
/// and ONLY wakes `iced` when SHM state, guest framebuffer, guest process lifecycle, `healthy`
/// status, or a single scheduled toast/HUD/FPS-decay deadline fires.
fn shm_watch_stream(cfg: &ShmWatchConfig) -> impl Stream<Item = Message> + use<> {
    let run_dir = cfg.run_dir.clone();
    let boot_at = cfg.boot_at;
    let next_wake_ms = Arc::clone(&cfg.next_wake_ms);
    let guest_controller = cfg.guest_controller.clone();
    iced::stream::channel(
        2,
        move |mut tx: iced::futures::channel::mpsc::Sender<Message>| async move {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let (done_tx, done_rx) = iced::futures::channel::oneshot::channel::<()>();
            let join = std::thread::Builder::new()
                .name("mzd-vm-gui-shm-watch".to_string())
                .spawn(move || {
                    let state_path = endpoint_path(&run_dir, STATE_SHM_FILE);
                    let disp_path = endpoint_path(&run_dir, DISPLAY_SHM_FILE);
                    let mut state_reader = StateShmReader::open(&state_path).ok();
                    let mut display_reader = DisplayShmHost::open_readonly(&disp_path).ok();
                    let mut last_state_seq: Option<u32> = None;
                    let mut last_disp_seq: Option<u32> = None;
                    let mut last_healthy = check_healthy_file(&run_dir);
                    let mut last_guest_state = guest_controller
                        .as_ref()
                        .and_then(|c| c.try_lock().ok().map(|mut g| g.poll_state()))
                        .unwrap_or(GuestProcessState::Standalone);
                    let mut poll_count: u8 = 0;

                    while !stop_bg.load(Ordering::Acquire) {
                        std::thread::sleep(SHM_POLL_INTERVAL);
                        if tx.is_closed() {
                            break;
                        }
                        if state_reader.is_none() {
                            state_reader = StateShmReader::open(&state_path).ok();
                        }
                        if display_reader.is_none() {
                            display_reader = DisplayShmHost::open_readonly(&disp_path).ok();
                        }
                        let s_seq = state_reader
                            .as_ref()
                            .and_then(StateShmReader::try_read)
                            .map(|s| s.seq);
                        let d_seq = display_reader.as_ref().map(DisplayShmHost::current_seq);

                        poll_count = poll_count.wrapping_add(1);
                        let healthy = if !last_healthy || poll_count.is_multiple_of(60) {
                            check_healthy_file(&run_dir)
                        } else {
                            last_healthy
                        };
                        let guest_state = if poll_count.is_multiple_of(25) {
                            guest_controller
                                .as_ref()
                                .and_then(|c| c.try_lock().ok().map(|mut g| g.poll_state()))
                                .unwrap_or(last_guest_state)
                        } else {
                            last_guest_state
                        };

                        let changed = s_seq != last_state_seq
                            || d_seq != last_disp_seq
                            || healthy != last_healthy
                            || guest_state != last_guest_state;
                        let wake_at = next_wake_ms.load(Ordering::Acquire);
                        let timer_due = wake_at != 0 && {
                            let now_ms = Instant::now()
                                .saturating_duration_since(boot_at)
                                .as_millis() as u64;
                            now_ms >= wake_at
                        };

                        if changed || timer_due {
                            if timer_due {
                                // Clear one-shot deadline until GUI schedules the next one.
                                next_wake_ms.store(0, Ordering::Release);
                            }
                            last_state_seq = s_seq;
                            last_disp_seq = d_seq;
                            last_healthy = healthy;
                            last_guest_state = guest_state;
                            let _ = tx.try_send(Message::Tick);
                        }
                    }
                    let _ = done_tx.send(());
                });
            let _ = done_rx.await;
            stop.store(true, Ordering::Release);
            if let Ok(handle) = join {
                let _ = handle.join();
            }
        },
    )
}

/// Launch the native HiDPI `iced 0.14` GUI event loop on the current (main) thread.
///
/// Automatically follows the host OS Light/Dark system theme (`linux-theme-detection` on
/// COSMIC/GNOME/KDE Wayland and native macOS appearance; overrideable via `ICED_THEME`).
pub fn run_gui(opts: GuiOptions<'_>) -> Result<(), String> {
    let run_dir = opts.run_dir.to_path_buf();
    let guest_id = opts.guest_id.to_string();
    let guest_controller = opts.guest_controller;
    let _display_host_ref = opts.display_host;

    iced::application(
        move || MzdVmGui::boot(run_dir.clone(), guest_id.clone(), guest_controller.clone()),
        MzdVmGui::update,
        MzdVmGui::view,
    )
    .title(MzdVmGui::title)
    .theme(MzdVmGui::theme)
    .subscription(MzdVmGui::subscription)
    .antialiasing(true)
    .window(window::Settings {
        size: Size::new(WIN_W, WIN_H),
        min_size: Some(Size::new(MIN_WIN_W, MIN_WIN_H)),
        position: window::Position::Centered,
        resizable: true,
        exit_on_close_request: true,
        ..window::Settings::default()
    })
    .run()
    .map_err(|e| format!("GUI event loop exited with error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xrgb_to_rgba_converts_channels_with_opaque_alpha() {
        let src = [0x00AA_BBCC, 0xFF11_2233, 0x0000_0000, 0x00FF_FFFF];
        let rgba = xrgb_to_rgba(&src);
        assert_eq!(
            rgba,
            vec![
                0xAA, 0xBB, 0xCC, 0xFF, // px 0
                0x11, 0x22, 0x33, 0xFF, // px 1
                0x00, 0x00, 0x00, 0xFF, // px 2
                0xFF, 0xFF, 0xFF, 0xFF, // px 3
            ]
        );
    }

    #[test]
    fn guest_frame_number_divides_seqlock_counter_by_two() {
        assert_eq!(guest_frame_number(0), 0);
        assert_eq!(guest_frame_number(2), 1);
        assert_eq!(guest_frame_number(36), 18);
        assert_eq!(guest_frame_number(120), 60);
    }

    #[test]
    fn frame_cache_key_ignores_unrelated_state_changes_in_guest_mode() {
        let mut s1 = MzdStateShm {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
            seq: 10,
            volume: 20,
            backlight_pct: 50,
            steering_deg_x10: 0,
            ..MzdStateShm::default()
        };
        let running = GuestProcessState::Running { generation: 1 };
        let k1 = FrameCacheKey::from_state(42, &s1, running);

        // Changing volume, state_seq, steering, or non-zero backlight must NOT invalidate
        // the Guest framebuffer cache when display.shm seq is unchanged.
        s1.seq = 11;
        s1.volume = 35;
        s1.backlight_pct = 80;
        s1.steering_deg_x10 = 180;
        assert_eq!(FrameCacheKey::from_state(42, &s1, running), k1);

        // A new display.shm frame or screen-off/scrim change MUST invalidate it.
        assert_ne!(FrameCacheKey::from_state(44, &s1, running), k1);
        s1.scrim_alpha = 64;
        assert_ne!(FrameCacheKey::from_state(42, &s1, running), k1);
    }

    #[test]
    fn frame_cache_key_switches_to_stopped_on_guest_exit_while_preserving_reverse_failover() {
        let exited = GuestProcessState::Exited {
            code: 0,
            generation: 1,
        };
        let acc_off = MzdStateShm {
            flags: MzdFlags::HAL_READY,
            ..MzdStateShm::default()
        };
        // Even if display.shm seq is stale/non-zero, an exited Guest MUST show Stopped, not stale Guest pixels.
        assert!(matches!(
            FrameCacheKey::from_state(42, &acc_off, exited),
            FrameCacheKey::Stopped {
                acc_on: false,
                exit_code: 0,
                ..
            }
        ));

        // FMVSS 111 Reverse failover MUST still take priority even when the Guest is stopped.
        let reverse_on = MzdStateShm {
            flags: MzdFlags::HAL_READY | MzdFlags::REVERSE_ACTIVE | MzdFlags::DRM_FAILOVER,
            ..MzdStateShm::default()
        };
        assert!(matches!(
            FrameCacheKey::from_state(42, &reverse_on, exited),
            FrameCacheKey::ReverseFailover { .. }
        ));
    }

    #[test]
    fn display_viewport_always_uses_linear_filter() {
        assert_eq!(DISPLAY_FILTER, image::FilterMethod::Linear);
    }

    #[test]
    fn rgba_buffer_pool_reuses_released_buffers_without_reallocating() {
        let mut pool = RgbaBufferPool::new();
        let frame_a = vec![0x0011_2233u32; 64];
        let frame_b = vec![0x0044_5566u32; 64];

        let b1 = pool.encode_xrgb(&frame_a);
        let ptr1 = b1.as_ptr();
        drop(b1); // sole remaining ref lives inside pool -> must recycle!

        let b2 = pool.encode_xrgb(&frame_b);
        assert_eq!(
            b2.as_ptr(),
            ptr1,
            "pool must recycle released Bytes buffer without allocating"
        );
        assert_eq!(&b2[0..4], &[0x44, 0x55, 0x66, 0xFF]);
    }

    #[test]
    fn fps_meter_tracks_60fps_stream_and_decays_to_zero_after_window() {
        let mut meter = FpsMeter::new();
        let t0 = Instant::now();
        for i in 0..60u64 {
            let ts = t0 + Duration::from_micros(i * 16_667);
            let _ = meter.record(ts);
        }
        assert_eq!(meter.prune(t0 + Duration::from_millis(999)), 60);
        assert_eq!(meter.prune(t0 + Duration::from_millis(2_100)), 0);
    }

    #[test]
    fn screen_touch_mapping_clamps_and_scales_across_hidpi_sizes() {
        let size = Size::new(800.0, 480.0);
        assert_eq!(map_point_to_cmu(Point::new(0.0, 0.0), size), (0, 0));
        assert_eq!(map_point_to_cmu(Point::new(400.0, 240.0), size), (400, 240));
        assert_eq!(map_point_to_cmu(Point::new(800.0, 480.0), size), (799, 479));
        assert_eq!(map_point_to_cmu(Point::new(-50.0, 999.0), size), (0, 479));

        let scaled = Size::new(400.0, 240.0);
        assert_eq!(
            map_point_to_cmu(Point::new(200.0, 120.0), scaled),
            (400, 240)
        );
    }

    #[test]
    fn scroll_accumulator_handles_fractional_trackpad_and_detent_scroll() {
        let mut acc = 0.0f32;
        assert_eq!(
            accumulate_scroll_steps(&mut acc, ScrollDelta::Pixels { x: 0.0, y: 12.0 }),
            0
        );
        assert_eq!(
            accumulate_scroll_steps(&mut acc, ScrollDelta::Pixels { x: 0.0, y: 12.0 }),
            1
        );
        assert_eq!(
            accumulate_scroll_steps(&mut acc, ScrollDelta::Lines { x: 0.0, y: -2.0 }),
            -2
        );
    }

    #[test]
    fn perceptual_volume_curve_preserves_endpoints_and_boosts_low_cruise_legibility() {
        assert_eq!(perceptual_volume_fill(0, 63), 0.0);
        assert_eq!(perceptual_volume_fill(63, 63), 1.0);
        let low_cruise = perceptual_volume_fill(16, 63);
        assert!(low_cruise > (16.0 / 63.0) && low_cruise < 0.5);
    }

    #[test]
    fn rgba_xrgb_roundtrip_is_exact() {
        let orig = [0x0012_3456, 0x00AB_CDEF, 0x0000_0000, 0x00FF_FFFF];
        let rgba = xrgb_to_rgba(&orig);
        assert_eq!(rgba_to_xrgb(&rgba), orig);
    }

    #[test]
    fn keyboard_shortcuts_preserve_os_chords_and_map_bench_keys() {
        let key_press =
            |code: key::Code, modifiers: keyboard::Modifiers| keyboard::Event::KeyPressed {
                key: keyboard::Key::Unidentified,
                modified_key: keyboard::Key::Unidentified,
                physical_key: key::Physical::Code(code),
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            };

        assert!(matches!(
            map_keyboard_shortcut(&key_press(key::Code::Escape, keyboard::Modifiers::empty())),
            Some(Message::ButtonTap(CarKey::Back, _))
        ));
        assert!(matches!(
            map_keyboard_shortcut(&key_press(key::Code::KeyS, keyboard::Modifiers::empty())),
            Some(Message::SaveScreenshot)
        ));
        assert!(matches!(
            map_keyboard_shortcut(&key_press(key::Code::KeyS, keyboard::Modifiers::SHIFT)),
            Some(Message::SaveBenchScreenshot)
        ));
        assert!(matches!(
            map_keyboard_shortcut(&key_press(key::Code::KeyL, keyboard::Modifiers::empty())),
            Some(Message::SaveLogs)
        ));
        assert!(matches!(
            map_keyboard_shortcut(&key_press(key::Code::KeyR, keyboard::Modifiers::empty())),
            Some(Message::ToggleReverse)
        ));
        assert!(matches!(
            map_keyboard_shortcut(&key_press(
                key::Code::BracketRight,
                keyboard::Modifiers::empty()
            )),
            Some(Message::CommanderRotary(1))
        ));
        assert!(matches!(
            map_keyboard_shortcut(&key_press(key::Code::Minus, keyboard::Modifiers::empty())),
            Some(Message::VolumeRotary(-1))
        ));
        assert!(
            map_keyboard_shortcut(&key_press(key::Code::KeyH, keyboard::Modifiers::COMMAND))
                .is_none()
        );
        assert!(
            map_keyboard_shortcut(&key_press(key::Code::KeyS, keyboard::Modifiers::CTRL)).is_none()
        );
    }

    #[test]
    fn all_adwaita_light_and_dark_styles_have_zero_shadow_for_wayland_damage_safety() {
        for light in [false, true] {
            let theme = adwaita_theme(light);
            let tok = NativeTokens::for_mode(light);
            for st in [
                window_canvas_style(tok)(&theme),
                headerbar_style(tok)(&theme),
                group_card_style(tok)(&theme),
                screen_frame_style(tok)(&theme),
                status_pill_style(tok.pill_neutral_bg)(&theme),
            ] {
                assert_eq!(st.shadow.color.a, 0.0);
            }
            for status in [
                button::Status::Active,
                button::Status::Hovered,
                button::Status::Pressed,
                button::Status::Disabled,
            ] {
                assert_eq!(adw_button_style(tok)(&theme, status).shadow.color.a, 0.0);
                assert_eq!(
                    adw_suggested_button_style(tok)(&theme, status)
                        .shadow
                        .color
                        .a,
                    0.0
                );
                assert_eq!(
                    adw_tinted_button_style(tok.danger_btn_bg, tok.danger_btn_hover)(
                        &theme, status
                    )
                    .shadow
                    .color
                    .a,
                    0.0
                );
            }
        }
    }
}
