// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-platform native zero-X11 `mzd-vm` graphical simulator (`mzd-vm run --gui`).
//!
//! Renders natively on:
//! - macOS (Cocoa / CoreGraphics)
//! - Linux Wayland-only (COSMIC, GNOME, KDE — strictly ZERO X11 / XCB / XWayland crates)
//! - Windows (Win32)
//!
//! Features a live `800×480` 5:3 CMU screen bezel (mouse click/drag -> binary `input.sock` touch),
//! virtual Mazda Commander & Volume knobs (scroll wheel + buttons), live Reverse / Night / ACC /
//! Camera-signal toggles + steering slider, live `state.shm` telemetry, and `S` PNG screenshot capture.
#![forbid(unsafe_code)]

use crate::render::{
    CMU_H, CMU_W, Canvas, FrameSource, capture_screenshot, compose_from_snapshot,
    read_state_or_default,
};
use mzd_protocol::{
    CameraSignalState, CarKey, DisplayShmHost, HAL_SOCK_FILE, HalClient, HalCommand, IgnitionState,
    InputPhase, MzdFlags, MzdInputEvent, MzdStateShm, ReverseSource, RotaryId, SimInject,
    VehicleGear, VideoStandard, endpoint_path,
};
use softbuffer::{Context, Surface};
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowAttributes, WindowId};

const WIN_W: usize = 1080;
const WIN_H: usize = 560;

const SCR_X: usize = 16;
const SCR_Y: usize = 16;
const SCR_W: usize = CMU_W;
const SCR_H: usize = CMU_H;

const DECK_X: usize = 832;
const DECK_W: usize = 232;

const CMD_CX: i32 = 948;
const CMD_CY: i32 = 96;
const CMD_R: i32 = 46;

#[derive(Clone, Copy)]
struct Rect {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

impl Rect {
    const fn new(x: usize, y: usize, w: usize, h: usize) -> Self {
        Self { x, y, w, h }
    }

    fn contains(self, px: usize, py: usize) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

const RECT_SCREEN: Rect = Rect::new(SCR_X, SCR_Y, SCR_W, SCR_H);
const RECT_CMD_ZONE: Rect = Rect::new(DECK_X, 16, DECK_W, 228);
const RECT_VOL_ZONE: Rect = Rect::new(DECK_X, 254, DECK_W, 96);

const BTN_CMD_CCW: Rect = Rect::new(844, 82, 42, 28);
const BTN_CMD_CW: Rect = Rect::new(1010, 82, 42, 28);
const BTN_NAV: Rect = Rect::new(844, 162, 66, 30);
const BTN_HOME: Rect = Rect::new(915, 162, 66, 30);
const BTN_MUSIC: Rect = Rect::new(986, 162, 66, 30);
const BTN_BACK: Rect = Rect::new(844, 198, 100, 30);
const BTN_FAV: Rect = Rect::new(952, 198, 100, 30);

const BTN_VOL_DOWN: Rect = Rect::new(844, 294, 60, 36);
const BTN_VOL_MUTE: Rect = Rect::new(912, 294, 72, 36);
const BTN_VOL_UP: Rect = Rect::new(992, 294, 60, 36);

const BTN_REV: Rect = Rect::new(844, 386, 100, 30);
const BTN_NIGHT: Rect = Rect::new(952, 386, 100, 30);
const BTN_ACC: Rect = Rect::new(844, 422, 100, 30);
const BTN_CAM: Rect = Rect::new(952, 422, 100, 30);
const RECT_STEER: Rect = Rect::new(844, 460, 208, 22);

const BTN_SHOT: Rect = Rect::new(844, 502, 208, 36);

/// Options controlling the native `mzd-vm` GUI session.
pub struct GuiOptions<'a> {
    pub run_dir: &'a Path,
    pub display_host: &'a DisplayShmHost,
    pub guest_id: &'a str,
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

struct MzdVmGuiApp<'a> {
    opts: GuiOptions<'a>,
    window: Option<Arc<Window>>,
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,
    injector: FastInjector,
    screen_fb: Vec<u32>,
    canvas_fb: Vec<u32>,
    cursor_logical: (f64, f64),
    touch_down: bool,
    steer_dragging: bool,
    last_touch_pos: Option<(usize, usize, Instant)>,
    cmd_angle_steps: i32,
    vol_angle_steps: i32,
    scroll_accum: f64,
    shot_counter: u32,
    toast: Option<(String, Instant)>,
    next_frame_at: Instant,
    last_source: FrameSource,
    last_snap: MzdStateShm,
    fatal_err: Option<String>,
}

impl<'a> MzdVmGuiApp<'a> {
    fn new(opts: GuiOptions<'a>) -> Self {
        let injector = FastInjector::new(opts.run_dir);
        let snap = read_state_or_default(opts.run_dir);
        Self {
            opts,
            window: None,
            surface: None,
            injector,
            screen_fb: vec![0u32; CMU_W * CMU_H],
            canvas_fb: vec![0u32; WIN_W * WIN_H],
            cursor_logical: (0.0, 0.0),
            touch_down: false,
            steer_dragging: false,
            last_touch_pos: None,
            cmd_angle_steps: 0,
            vol_angle_steps: 0,
            scroll_accum: 0.0,
            shot_counter: 0,
            toast: None,
            next_frame_at: Instant::now(),
            last_source: FrameSource::Waiting,
            last_snap: snap,
            fatal_err: None,
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn save_hotkey_screenshot(&mut self) {
        self.shot_counter += 1;
        let out_path = self
            .opts
            .run_dir
            .join(format!("screenshot-{:03}.png", self.shot_counter));
        match capture_screenshot(self.opts.run_dir, Some(self.opts.display_host), &out_path) {
            Ok(src) => {
                eprintln!(
                    "mzd-vm: saved 800x480 PNG -> {} (source={})",
                    out_path.display(),
                    src.label()
                );
                self.set_toast(format!("SAVED SCREENSHOT-{:03}.PNG", self.shot_counter));
            }
            Err(e) => {
                eprintln!("mzd-vm: screenshot failed: {e}");
                self.set_toast("SCREENSHOT ERROR");
            }
        }
    }

    fn toggle_reverse(&mut self) {
        let engaged = !self.last_snap.is_reverse();
        self.injector.send_inject(SimInject::Reverse {
            engaged,
            source: ReverseSource::Sim,
        });
        self.set_toast(if engaged {
            "REVERSE: ENGAGED"
        } else {
            "REVERSE: OFF"
        });
    }

    fn toggle_night(&mut self) {
        let night_mode = !self.last_snap.is_night_mode();
        self.injector.send_inject(SimInject::Illumination {
            night_mode,
            dimmer_level: if night_mode { 30 } else { 80 },
        });
        self.set_toast(if night_mode {
            "ILLUMINATION: NIGHT"
        } else {
            "ILLUMINATION: DAY"
        });
    }

    fn toggle_acc(&mut self) {
        let on = !self.last_snap.is_acc_on();
        self.injector.send_inject(SimInject::Acc {
            on,
            ignition: if on {
                IgnitionState::Run
            } else {
                IgnitionState::Off
            },
        });
        self.set_toast(if on { "ACC: ON" } else { "ACC: OFF (QUIESCE)" });
    }

    fn cycle_camera_signal(&mut self) {
        let next = match self.last_snap.camera_sig_state {
            0 => CameraSignalState::Locked,
            2 => CameraSignalState::NoSignal,
            _ => CameraSignalState::Unknown,
        };
        self.injector.send_inject(SimInject::CameraSignal {
            signal: next,
            standard: VideoStandard::Ntsc,
            power_good: next == CameraSignalState::Locked,
        });
        self.set_toast(match next {
            CameraSignalState::Locked => "CAMERA: LOCKED",
            CameraSignalState::NoSignal => "CAMERA: NO SIGNAL",
            CameraSignalState::Unknown => "CAMERA: AUTO",
        });
    }

    fn update_steering_from_x(&mut self, lx: usize) {
        let clamped = lx.clamp(RECT_STEER.x, RECT_STEER.x + RECT_STEER.w);
        let frac = (clamped - RECT_STEER.x) as f32 / (RECT_STEER.w as f32);
        let deg = (frac * 90.0 - 45.0).round();
        let steer_x10 = (deg * 10.0) as i16;
        let gear = VehicleGear::try_from(self.last_snap.gear).unwrap_or(VehicleGear::Park);
        self.injector.send_inject(SimInject::Vehicle {
            speed_kph_x10: self.last_snap.speed_kph_x10,
            steering_deg_x10: steer_x10,
            gear,
            parking_brake: self.last_snap.has_flag(MzdFlags::PARKING_BRAKE),
        });
    }

    fn send_commander_rotary(&mut self, delta: i16) {
        if delta == 0 {
            return;
        }
        self.cmd_angle_steps = self.cmd_angle_steps.wrapping_add(i32::from(delta));
        self.injector
            .send_inject(SimInject::Input(MzdInputEvent::rotary(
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
        self.vol_angle_steps = self.vol_angle_steps.wrapping_add(i32::from(delta));
        self.injector
            .send_inject(SimInject::Input(MzdInputEvent::rotary(
                0,
                RotaryId::Volume,
                delta,
                0,
            )));
    }

    fn handle_left_press(&mut self, lx: usize, ly: usize) {
        if RECT_SCREEN.contains(lx, ly) {
            let sx = (lx - SCR_X).min(SCR_W - 1);
            let sy = (ly - SCR_Y).min(SCR_H - 1);
            self.touch_down = true;
            self.last_touch_pos = Some((sx, sy, Instant::now()));
            self.injector
                .send_inject(SimInject::Input(MzdInputEvent::touch(
                    0,
                    0,
                    InputPhase::Down,
                    sx as i16,
                    sy as i16,
                    0,
                )));
            return;
        }

        if RECT_STEER.contains(lx, ly) {
            self.steer_dragging = true;
            self.update_steering_from_x(lx);
            return;
        }

        // Commander dial center + 4-way tilt ring
        let dx = lx as i32 - CMD_CX;
        let dy = ly as i32 - CMD_CY;
        let d2 = dx * dx + dy * dy;
        if d2 <= CMD_R * CMD_R {
            if d2 <= 20 * 20 {
                self.injector.tap_button(CarKey::CommanderPush);
                self.set_toast("CMD: PUSH");
            } else if dx.abs() > dy.abs() {
                if dx < 0 {
                    self.injector.tap_button(CarKey::CommanderLeft);
                    self.set_toast("CMD: LEFT");
                } else {
                    self.injector.tap_button(CarKey::CommanderRight);
                    self.set_toast("CMD: RIGHT");
                }
            } else if dy < 0 {
                self.injector.tap_button(CarKey::CommanderUp);
                self.set_toast("CMD: UP");
            } else {
                self.injector.tap_button(CarKey::CommanderDown);
                self.set_toast("CMD: DOWN");
            }
            return;
        }

        if BTN_CMD_CCW.contains(lx, ly) {
            self.send_commander_rotary(-1);
        } else if BTN_CMD_CW.contains(lx, ly) {
            self.send_commander_rotary(1);
        } else if BTN_NAV.contains(lx, ly) {
            self.injector.tap_button(CarKey::Nav);
            self.set_toast("BTN: NAV");
        } else if BTN_HOME.contains(lx, ly) {
            self.injector.tap_button(CarKey::Home);
            self.set_toast("BTN: HOME");
        } else if BTN_MUSIC.contains(lx, ly) {
            self.injector.tap_button(CarKey::Music);
            self.set_toast("BTN: MUSIC");
        } else if BTN_BACK.contains(lx, ly) {
            self.injector.tap_button(CarKey::Back);
            self.set_toast("BTN: BACK");
        } else if BTN_FAV.contains(lx, ly) {
            self.injector.tap_button(CarKey::Favorites);
            self.set_toast("BTN: FAVORITES");
        } else if BTN_VOL_DOWN.contains(lx, ly) {
            self.send_volume_rotary(-1);
        } else if BTN_VOL_UP.contains(lx, ly) {
            self.send_volume_rotary(1);
        } else if BTN_VOL_MUTE.contains(lx, ly) {
            self.injector.tap_button(CarKey::SwcMute);
            self.set_toast("AUDIO: MUTE TAP");
        } else if BTN_REV.contains(lx, ly) {
            self.toggle_reverse();
        } else if BTN_NIGHT.contains(lx, ly) {
            self.toggle_night();
        } else if BTN_ACC.contains(lx, ly) {
            self.toggle_acc();
        } else if BTN_CAM.contains(lx, ly) {
            self.cycle_camera_signal();
        } else if BTN_SHOT.contains(lx, ly) {
            self.save_hotkey_screenshot();
        }
    }

    fn handle_left_release(&mut self, lx: usize, ly: usize) {
        self.steer_dragging = false;
        if self.touch_down {
            self.touch_down = false;
            let sx = lx.saturating_sub(SCR_X).min(SCR_W - 1);
            let sy = ly.saturating_sub(SCR_Y).min(SCR_H - 1);
            self.last_touch_pos = Some((sx, sy, Instant::now()));
            self.injector
                .send_inject(SimInject::Input(MzdInputEvent::touch(
                    0,
                    0,
                    InputPhase::Up,
                    sx as i16,
                    sy as i16,
                    0,
                )));
        }
    }

    fn handle_cursor_move(&mut self, lx: usize, ly: usize) {
        if self.touch_down {
            let sx = lx.saturating_sub(SCR_X).min(SCR_W - 1);
            let sy = ly.saturating_sub(SCR_Y).min(SCR_H - 1);
            self.last_touch_pos = Some((sx, sy, Instant::now()));
            self.injector
                .send_inject(SimInject::Input(MzdInputEvent::touch(
                    0,
                    0,
                    InputPhase::Move,
                    sx as i16,
                    sy as i16,
                    0,
                )));
        } else if self.steer_dragging {
            self.update_steering_from_x(lx);
        }
    }

    fn handle_scroll(&mut self, delta: MouseScrollDelta) {
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => f64::from(y),
            MouseScrollDelta::PixelDelta(p) => p.y / 24.0,
        };
        self.scroll_accum += lines;
        let steps = self.scroll_accum.trunc() as i16;
        if steps == 0 {
            return;
        }
        self.scroll_accum -= f64::from(steps);

        let lx = self.cursor_logical.0.max(0.0) as usize;
        let ly = self.cursor_logical.1.max(0.0) as usize;
        if RECT_VOL_ZONE.contains(lx, ly) {
            self.send_volume_rotary(steps);
        } else if RECT_CMD_ZONE.contains(lx, ly) || RECT_SCREEN.contains(lx, ly) {
            self.send_commander_rotary(steps);
        }
    }

    fn render_full_bench(&mut self) {
        self.injector.drain();
        let snap = read_state_or_default(self.opts.run_dir);
        let source = compose_from_snapshot(
            self.opts.run_dir,
            Some(self.opts.display_host),
            &snap,
            &mut self.screen_fb,
        );
        self.last_snap = snap;
        self.last_source = source;

        let healthy = fs::symlink_metadata(self.opts.run_dir.join("healthy"))
            .map(|m| !m.file_type().is_symlink() && m.is_file())
            .unwrap_or(false);

        let mut c = Canvas::new(&mut self.canvas_fb, WIN_W, WIN_H);
        c.clear(0x11151D);

        // 1. Screen bezel + 800x480 live CMU display
        c.fill_rect(SCR_X - 4, SCR_Y - 4, SCR_W + 8, SCR_H + 8, 0x2A3242);
        c.blit(SCR_X, SCR_Y, &self.screen_fb, SCR_W, SCR_H);

        // Transient touch indicator overlay
        if let Some((tx, ty, at)) = self.last_touch_pos
            && at.elapsed() < Duration::from_millis(320)
        {
            let cx = (SCR_X + tx) as i32;
            let cy = (SCR_Y + ty) as i32;
            c.draw_circle_ring(cx, cy, 14, 2, 0x5CC8FF);
            c.fill_circle(cx, cy, 4, 0xFFFFFF);
        }

        // 2. Bottom Telemetry Strip
        c.fill_rect(SCR_X, 506, SCR_W, 40, 0x1A202C);
        c.draw_rect(SCR_X, 506, SCR_W, 40, 0x2F394D);

        let gear = match snap.gear {
            1 => "P",
            2 => "R",
            3 => "N",
            4 => "D",
            5 => "L",
            _ => "?",
        };
        let src_tag = match source {
            FrameSource::Guest(seq) => format!("SHM#{seq}"),
            FrameSource::ReverseFailover => "FAILOVER".to_string(),
            FrameSource::Waiting => "WAIT".to_string(),
        };
        let row1 = format!(
            "VOL:{:02}/{} BL:{:03}% BAT:{:.1}V GEAR:{} SPD:{:.0}KPH {} {}",
            snap.volume,
            snap.max_volume,
            snap.backlight_pct,
            f32::from(snap.battery_mv) / 1000.0,
            gear,
            snap.speed_kph(),
            if healthy { "HEALTHY" } else { "BOOTING" },
            src_tag,
        );
        c.draw_text(26, 514, &row1, 1, 0xDCE6F7);

        let toast_line = if let Some((ref msg, at)) = self.toast
            && at.elapsed() < Duration::from_secs(3)
        {
            msg.as_str()
        } else {
            "HOTKEYS: [S] SHOT  [R] REV  [N] NIGHT  [A] ACC  [ARROWS/ENTER] CMD  [ESC] QUIT"
        };
        let toast_col = if self
            .toast
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(3))
        {
            0x7EE787
        } else {
            0x8795AD
        };
        c.draw_text(26, 530, toast_line, 1, toast_col);

        // 3. Right Control Deck — Commander Cluster
        c.fill_rect(DECK_X, 16, DECK_W, 228, 0x1A202C);
        c.draw_rect(DECK_X, 16, DECK_W, 228, 0x2F394D);
        c.draw_text(DECK_X + 12, 24, "COMMANDER KNOB (SCROLL)", 1, 0x9BB0CE);

        // Rotary dial graphics
        c.fill_circle(CMD_CX, CMD_CY, CMD_R, 0x242C3B);
        c.draw_circle_ring(CMD_CX, CMD_CY, CMD_R, 3, 0x5C6B84);
        c.fill_circle(CMD_CX, CMD_CY, 20, 0x333E52);
        c.draw_circle_ring(CMD_CX, CMD_CY, 20, 2, 0x8BA0C2);
        // Rotating detent tick marker
        let angle = (self.cmd_angle_steps as f32) * 0.45;
        let ix = CMD_CX + (angle.cos() * 34.0).round() as i32;
        let iy = CMD_CY + (angle.sin() * 34.0).round() as i32;
        c.fill_circle(ix, iy, 4, 0x58B4FF);
        c.draw_text(
            (CMD_CX - 11) as usize,
            (CMD_CY - 3) as usize,
            "OK",
            1,
            0xFFFFFF,
        );
        c.draw_text(
            (CMD_CX - 3) as usize,
            (CMD_CY - 38) as usize,
            "^",
            1,
            0xC0D0E8,
        );
        c.draw_text(
            (CMD_CX - 3) as usize,
            (CMD_CY + 30) as usize,
            "V",
            1,
            0xC0D0E8,
        );
        c.draw_text(
            (CMD_CX - 37) as usize,
            (CMD_CY - 3) as usize,
            "<",
            1,
            0xC0D0E8,
        );
        c.draw_text(
            (CMD_CX + 32) as usize,
            (CMD_CY - 3) as usize,
            ">",
            1,
            0xC0D0E8,
        );

        draw_button(&mut c, BTN_CMD_CCW, "CCW", 0x252E3E, 0x4A576E, 0xE2ECFA);
        draw_button(&mut c, BTN_CMD_CW, "CW", 0x252E3E, 0x4A576E, 0xE2ECFA);
        draw_button(&mut c, BTN_NAV, "NAV", 0x252E3E, 0x4A576E, 0xE2ECFA);
        draw_button(&mut c, BTN_HOME, "HOME", 0x252E3E, 0x4A576E, 0xE2ECFA);
        draw_button(&mut c, BTN_MUSIC, "MUSIC", 0x252E3E, 0x4A576E, 0xE2ECFA);
        draw_button(&mut c, BTN_BACK, "BACK", 0x252E3E, 0x4A576E, 0xE2ECFA);
        draw_button(&mut c, BTN_FAV, "FAV", 0x252E3E, 0x4A576E, 0xE2ECFA);

        // 4. Right Control Deck — Volume Cluster
        c.fill_rect(DECK_X, 254, DECK_W, 96, 0x1A202C);
        c.draw_rect(DECK_X, 254, DECK_W, 96, 0x2F394D);
        let vol_hdr = format!(
            "VOLUME ({:02}/{}) {}",
            snap.volume,
            snap.max_volume,
            if snap.has_flag(MzdFlags::MUTED) {
                "MUTED"
            } else {
                ""
            }
        );
        c.draw_text(DECK_X + 12, 264, &vol_hdr, 1, 0x9BB0CE);
        // Volume progress bar
        c.fill_rect(844, 279, 208, 7, 0x10141C);
        let fill_w = (usize::from(snap.volume) * 208) / usize::from(snap.max_volume.max(1));
        let vol_col = if snap.has_flag(MzdFlags::MUTED) {
            0x8A3B3B
        } else {
            0x3E9AFF
        };
        c.fill_rect(844, 279, fill_w.min(208), 7, vol_col);
        draw_button(&mut c, BTN_VOL_DOWN, "VOL-", 0x252E3E, 0x4A576E, 0xE2ECFA);
        draw_button(
            &mut c,
            BTN_VOL_MUTE,
            "MUTE",
            if snap.has_flag(MzdFlags::MUTED) {
                0x7D2626
            } else {
                0x252E3E
            },
            0x4A576E,
            0xE2ECFA,
        );
        draw_button(&mut c, BTN_VOL_UP, "VOL+", 0x252E3E, 0x4A576E, 0xE2ECFA);

        // 5. Right Control Deck — Vehicle Signals + Steering Slider
        c.fill_rect(DECK_X, 360, DECK_W, 130, 0x1A202C);
        c.draw_rect(DECK_X, 360, DECK_W, 130, 0x2F394D);
        c.draw_text(DECK_X + 12, 369, "VEHICLE SIGNALS", 1, 0x9BB0CE);

        let rev_on = snap.is_reverse();
        let night_on = snap.is_night_mode();
        let acc_on = snap.is_acc_on();
        draw_button(
            &mut c,
            BTN_REV,
            if rev_on { "REV: ON" } else { "REV: OFF" },
            if rev_on { 0xB82A2A } else { 0x252E3E },
            if rev_on { 0xFF6B6B } else { 0x4A576E },
            0xFFFFFF,
        );
        draw_button(
            &mut c,
            BTN_NIGHT,
            if night_on { "NIGHT: ON" } else { "DAY MODE" },
            if night_on { 0x3A348A } else { 0x252E3E },
            if night_on { 0x8F86FF } else { 0x4A576E },
            0xFFFFFF,
        );
        draw_button(
            &mut c,
            BTN_ACC,
            if acc_on { "ACC: ON" } else { "ACC: OFF" },
            if acc_on { 0x1E6B3C } else { 0x5C2B2B },
            if acc_on { 0x4CE084 } else { 0xB84A4A },
            0xFFFFFF,
        );
        let cam_lbl = match snap.camera_sig_state {
            2 => "CAM: LOCK",
            1 => "CAM: NONE",
            _ => "CAM: AUTO",
        };
        draw_button(&mut c, BTN_CAM, cam_lbl, 0x252E3E, 0x4A576E, 0xE2ECFA);

        // Steering slider bar (-45 .. +45 deg)
        c.fill_rect(
            RECT_STEER.x,
            RECT_STEER.y,
            RECT_STEER.w,
            RECT_STEER.h,
            0x10141C,
        );
        c.draw_rect(
            RECT_STEER.x,
            RECT_STEER.y,
            RECT_STEER.w,
            RECT_STEER.h,
            0x424E63,
        );
        let steer_deg = f32::from(snap.steering_deg_x10) * 0.1;
        let thumb_frac = ((steer_deg + 45.0) / 90.0).clamp(0.0, 1.0);
        let thumb_x = RECT_STEER.x + ((RECT_STEER.w - 10) as f32 * thumb_frac).round() as usize;
        c.fill_rect(thumb_x, RECT_STEER.y + 2, 10, RECT_STEER.h - 4, 0x4DA6FF);
        let steer_txt = format!("STEER {:+.0} DEG", steer_deg);
        c.draw_text(RECT_STEER.x + 62, RECT_STEER.y + 7, &steer_txt, 1, 0xDCE6F7);

        // 6. Screenshot Action Button
        draw_button(
            &mut c,
            BTN_SHOT,
            "SCREENSHOT PNG [S]",
            0x21487A,
            0x56A0FF,
            0xFFFFFF,
        );
    }

    fn present_to_surface(&mut self) {
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let (Some(nw), Some(nh)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };
        self.render_full_bench();

        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        if surface.resize(nw, nh).is_err() {
            return;
        }
        let Ok(mut buf) = surface.buffer_mut() else {
            return;
        };
        let pw = size.width as usize;
        let ph = size.height as usize;

        if pw == WIN_W && ph == WIN_H {
            buf[..WIN_W * WIN_H].copy_from_slice(&self.canvas_fb);
        } else {
            for y in 0..ph {
                let sy = (y * WIN_H) / ph;
                let src_row = &self.canvas_fb[sy * WIN_W..(sy + 1) * WIN_W];
                let dst_row = &mut buf[y * pw..(y + 1) * pw];
                for (x, dst) in dst_row.iter_mut().enumerate() {
                    let sx = (x * WIN_W) / pw;
                    *dst = src_row[sx];
                }
            }
        }
        let _ = buf.present();
    }

    fn physical_to_logical(&self, px: f64, py: f64) -> (f64, f64) {
        let Some(window) = self.window.as_ref() else {
            return (px, py);
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return (px, py);
        }
        (
            px * (WIN_W as f64) / f64::from(size.width),
            py * (WIN_H as f64) / f64::from(size.height),
        )
    }
}

fn draw_button(c: &mut Canvas<'_>, r: Rect, label: &str, fill: u32, border: u32, text_col: u32) {
    c.fill_rect(r.x, r.y, r.w, r.h, fill);
    c.draw_rect(r.x, r.y, r.w, r.h, border);
    let tw = Canvas::text_width(label, 1);
    let tx = r.x + r.w.saturating_sub(tw) / 2;
    let ty = r.y + r.h.saturating_sub(7) / 2;
    c.draw_text(tx, ty, label, 1, text_col);
}

impl ApplicationHandler for MzdVmGuiApp<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title(format!(
                "mzd-vm — Mazda Connect Gen-1 Simulator ({})",
                self.opts.guest_id
            ))
            .with_inner_size(LogicalSize::new(WIN_W as f64, WIN_H as f64))
            .with_min_inner_size(LogicalSize::new((WIN_W / 2) as f64, (WIN_H / 2) as f64));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.fatal_err = Some(format!("failed to create native GUI window: {e}"));
                event_loop.exit();
                return;
            }
        };
        let context = match Context::new(Arc::clone(&window)) {
            Ok(ctx) => ctx,
            Err(e) => {
                self.fatal_err = Some(format!("failed to create softbuffer context: {e}"));
                event_loop.exit();
                return;
            }
        };
        let surface = match Surface::new(&context, Arc::clone(&window)) {
            Ok(s) => s,
            Err(e) => {
                self.fatal_err = Some(format!("failed to create softbuffer surface: {e}"));
                event_loop.exit();
                return;
            }
        };
        window.request_redraw();
        self.window = Some(window);
        self.surface = Some(surface);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.present_to_surface(),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_logical = self.physical_to_logical(position.x, position.y);
                let lx = self.cursor_logical.0.max(0.0) as usize;
                let ly = self.cursor_logical.1.max(0.0) as usize;
                self.handle_cursor_move(lx, ly);
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                let lx = self.cursor_logical.0.max(0.0) as usize;
                let ly = self.cursor_logical.1.max(0.0) as usize;
                match state {
                    ElementState::Pressed => self.handle_left_press(lx, ly),
                    ElementState::Released => self.handle_left_release(lx, ly),
                }
                if let Some(w) = self.window.as_ref() {
                    w.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.handle_scroll(delta);
                if let Some(w) = self.window.as_ref() {
                    w.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    match code {
                        KeyCode::Escape => event_loop.exit(),
                        KeyCode::KeyS => self.save_hotkey_screenshot(),
                        KeyCode::KeyR => self.toggle_reverse(),
                        KeyCode::KeyN => self.toggle_night(),
                        KeyCode::KeyA => self.toggle_acc(),
                        KeyCode::KeyH => self.injector.tap_button(CarKey::Home),
                        KeyCode::KeyM => self.injector.tap_button(CarKey::SwcMute),
                        KeyCode::Backspace => self.injector.tap_button(CarKey::Back),
                        KeyCode::Enter | KeyCode::Space => {
                            self.injector.tap_button(CarKey::CommanderPush);
                        }
                        KeyCode::ArrowUp => self.injector.tap_button(CarKey::CommanderUp),
                        KeyCode::ArrowDown => self.injector.tap_button(CarKey::CommanderDown),
                        KeyCode::ArrowLeft => self.injector.tap_button(CarKey::CommanderLeft),
                        KeyCode::ArrowRight => self.injector.tap_button(CarKey::CommanderRight),
                        KeyCode::BracketLeft => self.send_commander_rotary(-1),
                        KeyCode::BracketRight => self.send_commander_rotary(1),
                        KeyCode::Minus => self.send_volume_rotary(-1),
                        KeyCode::Equal => self.send_volume_rotary(1),
                        _ => {}
                    }
                    if let Some(w) = self.window.as_ref() {
                        w.request_redraw();
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.next_frame_at {
            self.next_frame_at = now + Duration::from_millis(16);
            if let Some(w) = self.window.as_ref() {
                w.request_redraw();
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_frame_at));
    }
}

/// Launch the native cross-platform GUI event loop on the current (main) thread.
pub fn run_gui(opts: GuiOptions<'_>) -> Result<(), String> {
    let event_loop =
        EventLoop::new().map_err(|e| format!("failed to create GUI event loop: {e}"))?;
    let mut app = MzdVmGuiApp::new(opts);
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("GUI event loop exited with error: {e}"))?;
    if let Some(err) = app.fatal_err {
        return Err(err);
    }
    Ok(())
}
