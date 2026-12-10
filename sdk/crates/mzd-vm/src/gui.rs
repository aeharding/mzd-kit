// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-platform native HiDPI zero-X11 `mzd-vm` graphical simulator (`mzd-vm run --gui`).
//!
//! Built on `iced 0.14` (`tiny-skia` CPU vector renderer + `cosmic-text` HiDPI shaping,
//! strictly ZERO X11/XCB/XWayland and ZERO `wgpu` runtime overhead):
//! - macOS (Cocoa / Retina)
//! - Linux Wayland-only (COSMIC, GNOME, KDE, WSL2+WSLg — zero X11)
//!
//! Features an automotive dark-obsidian bezel around the live `800×480` 5:3 CMU framebuffer
//! (`image-without-codecs` RGBA handle + 1:1 mouse touch `Down`/`Move`/`Up` forwarding),
//! tactile anti-aliased vector `canvas` Commander & Volume rotary knobs, native signal toggles
//! (`REV`, `NIGHT`, `ACC`, `CAM`), smooth steering slider, live `state.shm` telemetry bar, and
//! `[S]` / Save PNG screenshot capture.
#![forbid(unsafe_code)]

mod theme;
mod widgets;

use crate::render::{
    CMU_H, CMU_W, FrameSource, capture_screenshot, compose_from_snapshot, read_state_or_default,
};
use iced::alignment::Vertical;
use iced::futures::Stream;
use iced::keyboard::{self, key};
use iced::widget::{
    button, canvas, column, container, image, row, slider, space, stack, text, toggler,
};
use iced::{
    Alignment, Color, ContentFit, Element, Length, Padding, Size, Subscription, Task, Theme, window,
};
use mzd_protocol::{
    AudioStream, CameraSignalState, CarKey, DISPLAY_SHM_FILE, DisplayShmHost, HAL_SOCK_FILE,
    HalClient, HalCommand, IgnitionState, InputPhase, MzdFlags, MzdInputEvent, MzdStateShm,
    ReverseSource, RotaryId, STATE_SHM_FILE, SimInject, StateShmReader, VehicleGear, VideoStandard,
    endpoint_path,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use theme::{
    AMBER, AMBER_DEEP, BG_SURFACE, BG_WELL, BORDER_KEY, EMERALD, EMERALD_DEEP, FONT_BOLD,
    FONT_MEDIUM, FONT_MONO, FONT_MONO_BOLD, FONT_SEMIBOLD, INDIGO_NIGHT, INDIGO_NIGHT_BG, RED_DEEP,
    RED_FAULT, SAPPHIRE, SLATE_QUIESCENT, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use widgets::{
    CommanderKnob, CommanderZone, ScreenTouchOverlay, VolumeKnob, perceptual_volume_fill,
};

const WIN_W: f32 = 1166.0;
const WIN_H: f32 = 628.0;
const MIN_WIN_W: f32 = 960.0;
const MIN_WIN_H: f32 = 540.0;

const DISPLAY_W: f32 = CMU_W as f32;
const DISPLAY_H: f32 = CMU_H as f32;
const LEFT_COL_W: f32 = 820.0;
const RIGHT_DECK_W: f32 = 304.0;

const TOAST_DURATION: Duration = Duration::from_secs(3);
const TOUCH_RIPPLE_DURATION: Duration = Duration::from_millis(320);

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

/// Fingerprint of the last composed `800×480` display frame so idle ticks allocate zero buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameCacheKey {
    display_seq: u32,
    state_seq: u32,
    flags: u32,
    steering_deg_x10: i16,
    camera_sig_state: u8,
    volume: u8,
    max_volume: u8,
    backlight_pct: u8,
    scrim_alpha: u8,
    battery_mv: u16,
}

impl FrameCacheKey {
    fn from_state(display_seq: u32, s: &MzdStateShm) -> Self {
        Self {
            display_seq,
            state_seq: s.seq,
            flags: s.flags,
            steering_deg_x10: s.steering_deg_x10,
            camera_sig_state: s.camera_sig_state,
            volume: s.volume,
            max_volume: s.max_volume,
            backlight_pct: s.backlight_pct,
            scrim_alpha: s.scrim_alpha,
            battery_mv: s.battery_mv,
        }
    }
}

/// Convert a software `0x00RRGGBB` XRGB8888 framebuffer into tightly packed `RGBA8888` bytes
/// for `iced::widget::image::Handle::from_rgba` (`image-without-codecs`).
pub(crate) fn xrgb_to_rgba(src_xrgb: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src_xrgb.len() * 4);
    for &px in src_xrgb {
        out.push(((px >> 16) & 0xFF) as u8);
        out.push(((px >> 8) & 0xFF) as u8);
        out.push((px & 0xFF) as u8);
        out.push(0xFF);
    }
    out
}

/// Convert `RGBA8888` screenshot bytes into `0x00RRGGBB` pixels for `crate::png::write_xrgb_png`.
pub(crate) fn rgba_to_xrgb(src_rgba: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(src_rgba.len() / 4);
    for &[r, g, b, _a] in src_rgba.as_chunks::<4>().0 {
        out.push((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b));
    }
    out
}

#[derive(Debug, Clone)]
pub(crate) enum Message {
    Tick,
    FrameDrawn,
    KeyEvent(keyboard::Event),
    SystemThemeChanged(iced::theme::Mode),
    ScreenTouchDown(i16, i16),
    ScreenTouchMove(i16, i16),
    ScreenTouchUp(i16, i16),
    CommanderZoneTap(CommanderZone),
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
    SaveScreenshot,
    SaveBenchScreenshot,
    BenchScreenshotCaptured(window::Screenshot),
    Quit,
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
    injector: FastInjector,
    state_reader: Option<StateShmReader>,
    display_reader: Option<DisplayShmHost>,
    screen_xrgb: Vec<u32>,
    display_handle: image::Handle,
    last_frame_key: Option<FrameCacheKey>,
    last_source: FrameSource,
    snap: MzdStateShm,
    healthy: bool,
    healthy_poll_counter: u8,
    cmd_angle_steps: i32,
    vol_angle_steps: i32,
    last_touch: Option<(i16, i16, Instant)>,
    touch_active: bool,
    shot_counter: u32,
    bench_shot_counter: u32,
    pending_bench_shot: bool,
    toast: Option<(String, ToastTone, Instant)>,
    transient_active: Arc<AtomicBool>,
    _host_theme_mode: iced::theme::Mode,
}

impl MzdVmGui {
    fn boot(run_dir: PathBuf, guest_id: String) -> (Self, Task<Message>) {
        let state_path = endpoint_path(&run_dir, STATE_SHM_FILE);
        let disp_path = endpoint_path(&run_dir, DISPLAY_SHM_FILE);
        let state_reader = StateShmReader::open(&state_path).ok();
        let display_reader = DisplayShmHost::open_readonly(&disp_path).ok();
        let snap = state_reader
            .as_ref()
            .and_then(StateShmReader::try_read)
            .unwrap_or_else(|| read_state_or_default(&run_dir));
        let healthy = check_healthy_file(&run_dir);
        let mut screen_xrgb = vec![0u32; CMU_W * CMU_H];
        let source =
            compose_from_snapshot(&run_dir, display_reader.as_ref(), &snap, &mut screen_xrgb);
        let disp_seq = display_reader
            .as_ref()
            .map_or(0, DisplayShmHost::current_seq);
        let display_handle =
            image::Handle::from_rgba(CMU_W as u32, CMU_H as u32, xrgb_to_rgba(&screen_xrgb));
        let last_frame_key = Some(FrameCacheKey::from_state(disp_seq, &snap));

        let app = Self {
            injector: FastInjector::new(&run_dir),
            run_dir,
            guest_id,
            state_reader,
            display_reader,
            screen_xrgb,
            display_handle,
            last_frame_key,
            last_source: source,
            snap,
            healthy,
            healthy_poll_counter: 0,
            cmd_angle_steps: 0,
            vol_angle_steps: 0,
            last_touch: None,
            touch_active: false,
            shot_counter: 0,
            bench_shot_counter: 0,
            pending_bench_shot: false,
            toast: None,
            transient_active: Arc::new(AtomicBool::new(false)),
            _host_theme_mode: iced::theme::Mode::Dark,
        };
        (app, Task::none())
    }

    fn sync_transient_flag(&self) {
        let active = self.toast.is_some() || self.last_touch.is_some();
        self.transient_active.store(active, Ordering::Release);
    }

    fn title(&self) -> String {
        format!("mzd-vm — Mazda Connect Gen-1 Simulator ({})", self.guest_id)
    }

    fn theme(&self) -> Theme {
        theme::obsidian_theme()
    }

    fn set_toast(&mut self, msg: impl Into<String>, tone: ToastTone) {
        self.toast = Some((msg.into(), tone, Instant::now()));
        self.sync_transient_flag();
    }

    fn poll_shm_and_refresh_display(&mut self) {
        self.injector.drain();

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
        self.snap = snap;

        // Check `healthy` marker roughly every ~240 ms (or immediately while booting).
        self.healthy_poll_counter = self.healthy_poll_counter.wrapping_add(1);
        if !self.healthy || self.healthy_poll_counter.is_multiple_of(15) {
            self.healthy =
                snap.has_flag(MzdFlags::GUEST_READY) || check_healthy_file(&self.run_dir);
        }

        // Expire transient toast / touch ripple cleanly.
        if let Some((_, _, at)) = self.toast
            && at.elapsed() >= TOAST_DURATION
        {
            self.toast = None;
        }
        if !self.touch_active
            && let Some((_, _, at)) = self.last_touch
            && at.elapsed() >= TOUCH_RIPPLE_DURATION
        {
            self.last_touch = None;
        }

        let disp_seq = self
            .display_reader
            .as_ref()
            .map_or(0, DisplayShmHost::current_seq);
        let key = FrameCacheKey::from_state(disp_seq, &snap);
        if self.last_frame_key != Some(key) {
            let source = compose_from_snapshot(
                &self.run_dir,
                self.display_reader.as_ref(),
                &snap,
                &mut self.screen_xrgb,
            );
            self.last_source = source;
            self.display_handle = image::Handle::from_rgba(
                CMU_W as u32,
                CMU_H as u32,
                xrgb_to_rgba(&self.screen_xrgb),
            );
            self.last_frame_key = Some(key);
        }
        self.sync_transient_flag();
    }

    fn save_hotkey_screenshot(&mut self) {
        self.shot_counter += 1;
        let out_path = self
            .run_dir
            .join(format!("screenshot-{:03}.png", self.shot_counter));
        match capture_screenshot(&self.run_dir, self.display_reader.as_ref(), &out_path) {
            Ok(src) => {
                eprintln!(
                    "mzd-vm: saved 800x480 PNG -> {} (source={})",
                    out_path.display(),
                    src.label()
                );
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
        self.injector.send_inject(SimInject::Reverse {
            engaged,
            source: ReverseSource::Sim,
        });
        self.set_toast(
            if engaged {
                "Reverse: Engaged (FMVSS 111)"
            } else {
                "Reverse: Off"
            },
            if engaged {
                ToastTone::Alert
            } else {
                ToastTone::Info
            },
        );
    }

    fn apply_night(&mut self, night_mode: bool) {
        self.injector.send_inject(SimInject::Illumination {
            night_mode,
            dimmer_level: if night_mode { 30 } else { 80 },
        });
        self.set_toast(
            if night_mode {
                "Illumination: Night (30%)"
            } else {
                "Illumination: Day (80%)"
            },
            ToastTone::Info,
        );
    }

    fn apply_acc(&mut self, on: bool) {
        self.injector.send_inject(SimInject::Acc {
            on,
            ignition: if on {
                IgnitionState::Run
            } else {
                IgnitionState::Off
            },
        });
        self.set_toast(
            if on {
                "ACC: On (Run)"
            } else {
                "ACC: Off (Quiesce)"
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
        self.injector.send_inject(SimInject::CameraSignal {
            signal: next,
            standard: VideoStandard::Ntsc,
            power_good: next == CameraSignalState::Locked,
        });
        match next {
            CameraSignalState::Locked => {
                self.set_toast("Camera: Locked (NTSC)", ToastTone::Success)
            }
            CameraSignalState::NoSignal => {
                self.set_toast("Camera: No Video Signal", ToastTone::Alert)
            }
            CameraSignalState::Unknown => self.set_toast("Camera: Auto", ToastTone::Info),
        }
    }

    fn set_steering_deg(&mut self, deg: i32) {
        let clamped = deg.clamp(-45, 45);
        let steer_x10 = (clamped * 10) as i16;
        let gear = VehicleGear::try_from(self.snap.gear).unwrap_or(VehicleGear::Park);
        self.injector.send_inject(SimInject::Vehicle {
            speed_kph_x10: self.snap.speed_kph_x10,
            steering_deg_x10: steer_x10,
            gear,
            parking_brake: self.snap.has_flag(MzdFlags::PARKING_BRAKE),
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
            Message::SystemThemeChanged(mode) => {
                self._host_theme_mode = mode;
            }
            Message::KeyEvent(ev) => {
                if let Some(mapped) = map_keyboard_shortcut(&ev) {
                    return self.update(mapped);
                }
            }
            Message::ScreenTouchDown(x, y) => {
                self.touch_active = true;
                self.last_touch = Some((x, y, Instant::now()));
                self.sync_transient_flag();
                self.injector
                    .send_inject(SimInject::Input(MzdInputEvent::touch(
                        0,
                        0,
                        InputPhase::Down,
                        x,
                        y,
                        0,
                    )));
            }
            Message::ScreenTouchMove(x, y) => {
                if self.touch_active {
                    self.last_touch = Some((x, y, Instant::now()));
                    self.sync_transient_flag();
                    self.injector
                        .send_inject(SimInject::Input(MzdInputEvent::touch(
                            0,
                            0,
                            InputPhase::Move,
                            x,
                            y,
                            0,
                        )));
                }
            }
            Message::ScreenTouchUp(x, y) => {
                self.touch_active = false;
                self.last_touch = Some((x, y, Instant::now()));
                self.sync_transient_flag();
                self.injector
                    .send_inject(SimInject::Input(MzdInputEvent::touch(
                        0,
                        0,
                        InputPhase::Up,
                        x,
                        y,
                        0,
                    )));
            }
            Message::CommanderZoneTap(zone) => {
                self.injector.tap_button(zone.car_key());
                self.set_toast(zone.toast_label(), ToastTone::Info);
            }
            Message::CommanderRotary(delta) => {
                self.send_commander_rotary(delta);
            }
            Message::VolumeRotary(delta) => {
                self.send_volume_rotary(delta);
            }
            Message::ButtonTap(key, label) => {
                self.injector.tap_button(key);
                self.set_toast(label, ToastTone::Info);
            }
            Message::MuteTap => {
                self.injector.tap_button(CarKey::SwcMute);
                self.set_toast("Audio: Mute Toggle", ToastTone::Info);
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
                self.set_toast("Steering: Centered (0°)", ToastTone::Info);
            }
            Message::SaveScreenshot => self.save_hotkey_screenshot(),
            Message::SaveBenchScreenshot => {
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
            Message::Quit => return iced::exit(),
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            shm_watch_subscription(self.run_dir.clone(), Arc::clone(&self.transient_active)),
            keyboard::listen().map(Message::KeyEvent),
            iced::system::theme_changes().map(Message::SystemThemeChanged),
        ];
        if self.pending_bench_shot {
            subs.push(window::frames().map(|_| Message::FrameDrawn));
        }
        Subscription::batch(subs)
    }

    fn view(&self) -> Element<'_, Message> {
        let left_column = column![self.view_display_bezel(), self.view_telemetry_bar()]
            .spacing(10)
            .width(Length::Fixed(LEFT_COL_W));

        let right_deck = column![
            self.view_commander_card(),
            self.view_volume_card(),
            self.view_vehicle_card(),
            self.view_screenshot_button(),
        ]
        .spacing(10)
        .width(Length::Fixed(RIGHT_DECK_W));

        let bench = row![left_column, right_deck]
            .spacing(14)
            .align_y(Alignment::Start);

        container(bench)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .padding(14)
            .style(theme::chassis_style)
            .into()
    }

    fn view_display_bezel(&self) -> Element<'_, Message> {
        let (src_label, src_bg, src_border, src_text) = match self.last_source {
            FrameSource::Guest(seq) => (
                format!("SHM #{seq}"),
                Color::from_rgba(0.08, 0.25, 0.42, 0.55),
                SAPPHIRE,
                SAPPHIRE,
            ),
            FrameSource::ReverseFailover => (
                "DRM FAILOVER".to_string(),
                Color::from_rgba(0.55, 0.11, 0.14, 0.65),
                RED_FAULT,
                Color::WHITE,
            ),
            FrameSource::Waiting => (
                "STANDBY".to_string(),
                BG_SURFACE,
                BORDER_KEY,
                TEXT_SECONDARY,
            ),
        };

        let (health_label, health_dot, health_bg, health_border, health_text) = if self.healthy {
            (
                "HEALTHY",
                EMERALD,
                Color::from_rgba(0.07, 0.33, 0.23, 0.50),
                EMERALD,
                EMERALD,
            )
        } else {
            (
                "BOOTING",
                AMBER,
                Color::from_rgba(0.45, 0.28, 0.05, 0.50),
                AMBER,
                AMBER,
            )
        };

        let bezel_header = row![
            row![
                container(space())
                    .width(Length::Fixed(7.0))
                    .height(Length::Fixed(7.0))
                    .style(theme::dot_style(if self.snap.is_reverse() {
                        RED_FAULT
                    } else if self.snap.is_acc_on() {
                        EMERALD
                    } else {
                        AMBER
                    })),
                text("MAZDA CONNECT GEN-1")
                    .size(11.0)
                    .font(FONT_SEMIBOLD)
                    .color(TEXT_PRIMARY),
                text("·").size(11.0).color(TEXT_MUTED),
                text("800×480 5:3")
                    .size(10.5)
                    .font(FONT_MONO)
                    .color(TEXT_MUTED),
                text("·").size(11.0).color(TEXT_MUTED),
                text(&self.guest_id)
                    .size(11.0)
                    .font(FONT_MEDIUM)
                    .color(TEXT_SECONDARY),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            space::horizontal(),
            row![
                badge_pill(src_label, None, src_bg, src_border, src_text),
                badge_pill(
                    health_label.to_string(),
                    Some(health_dot),
                    health_bg,
                    health_border,
                    health_text,
                ),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        ]
        .height(Length::Fixed(22.0))
        .align_y(Alignment::Center);

        let screen_img = image(&self.display_handle)
            .width(Length::Fixed(DISPLAY_W))
            .height(Length::Fixed(DISPLAY_H))
            .content_fit(ContentFit::Fill)
            .filter_method(image::FilterMethod::Nearest);

        let touch_overlay = canvas(ScreenTouchOverlay {
            last_touch: self.last_touch,
            touch_active: self.touch_active,
        })
        .width(Length::Fixed(DISPLAY_W))
        .height(Length::Fixed(DISPLAY_H));

        let screen_well = container(stack![screen_img, touch_overlay])
            .padding(1)
            .style(theme::screen_well_style);

        container(column![bezel_header, screen_well].spacing(8))
            .width(Length::Fixed(LEFT_COL_W))
            .padding(Padding {
                top: 8.0,
                right: 9.0,
                bottom: 9.0,
                left: 9.0,
            })
            .style(theme::bezel_style)
            .into()
    }

    fn view_telemetry_bar(&self) -> Element<'_, Message> {
        let gear_str = match self.snap.gear {
            1 => "P",
            2 => "R",
            3 => "N",
            4 => "D",
            5 => "L",
            _ => "?",
        };
        let gear_accent = match self.snap.gear {
            2 => Some(RED_FAULT),
            4 => Some(EMERALD),
            _ => None,
        };
        let muted = self.snap.has_flag(MzdFlags::MUTED);
        let vol_str = if muted {
            format!("MUTE ({:02})", self.snap.volume)
        } else {
            format!("{:02}/{}", self.snap.volume, self.snap.max_volume)
        };
        let vol_color = if muted { SLATE_QUIESCENT } else { SAPPHIRE };

        let telemetry_row = row![
            telemetry_chip(
                "GEAR",
                gear_str.to_string(),
                gear_accent.unwrap_or(TEXT_PRIMARY),
                gear_accent,
            ),
            telemetry_chip(
                "SPEED",
                format!("{:.1} km/h", self.snap.speed_kph()),
                TEXT_PRIMARY,
                None,
            ),
            telemetry_chip("VOL", vol_str, vol_color, None),
            telemetry_chip(
                "BL",
                format!("{}%", self.snap.backlight_pct),
                TEXT_PRIMARY,
                None,
            ),
            telemetry_chip(
                "BATT",
                format!("{:.1}V", f32::from(self.snap.battery_mv) / 1000.0),
                if self.snap.battery_mv > 0 && self.snap.battery_mv < 11_500 {
                    AMBER
                } else {
                    EMERALD
                },
                None,
            ),
            telemetry_chip(
                "AMP",
                if self.snap.has_flag(MzdFlags::BOSE_AMP) {
                    "BOSE"
                } else {
                    "STD"
                }
                .to_string(),
                TEXT_SECONDARY,
                None,
            ),
            space::horizontal(),
            telemetry_chip("SHM", format!("#{}", self.snap.seq), TEXT_SECONDARY, None,),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let footer_row: Element<'_, Message> = if let Some((ref msg, tone, _at)) = self.toast {
            let col = match tone {
                ToastTone::Success => EMERALD,
                ToastTone::Info => SAPPHIRE,
                ToastTone::Alert => RED_FAULT,
            };
            row![
                container(space())
                    .width(Length::Fixed(6.0))
                    .height(Length::Fixed(6.0))
                    .style(theme::dot_style(col)),
                text(msg)
                    .size(11.0)
                    .font(FONT_SEMIBOLD)
                    .wrapping(text::Wrapping::None)
                    .color(col),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .into()
        } else {
            text("[S] Shot · [R] Rev · [N] Night · [A] ACC · [M] Mute · [Arrows/Enter] Cmd · [ [ / ] ] Dial · [-/+] Vol · [Esc] Quit")
                .size(10.5)
                .font(FONT_MONO)
                .wrapping(text::Wrapping::None)
                .color(TEXT_MUTED)
                .into()
        };

        container(column![telemetry_row, footer_row].spacing(6))
            .width(Length::Fixed(LEFT_COL_W))
            .height(Length::Fixed(60.0))
            .padding(Padding::from([7.0, 10.0]))
            .style(theme::card_style)
            .into()
    }

    fn view_commander_card(&self) -> Element<'_, Message> {
        let header = row![
            text("COMMANDER")
                .size(11.0)
                .font(FONT_SEMIBOLD)
                .color(TEXT_SECONDARY),
            space::horizontal(),
            text("SCROLL · TILT · PUSH")
                .size(9.5)
                .font(FONT_MONO)
                .color(TEXT_MUTED),
        ]
        .align_y(Alignment::Center);

        let ccw_btn = button(
            text("CCW")
                .size(10.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .width(Length::Fill)
                .height(Length::Fill)
                .center(),
        )
        .width(Length::Fixed(46.0))
        .height(Length::Fixed(32.0))
        .padding(0)
        .style(theme::console_key_style)
        .on_press(Message::CommanderRotary(-1));

        let cw_btn = button(
            text("CW")
                .size(10.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .width(Length::Fill)
                .height(Length::Fill)
                .center(),
        )
        .width(Length::Fixed(46.0))
        .height(Length::Fixed(32.0))
        .padding(0)
        .style(theme::console_key_style)
        .on_press(Message::CommanderRotary(1));

        let knob = canvas(CommanderKnob {
            angle_steps: self.cmd_angle_steps,
        })
        .width(Length::Fixed(130.0))
        .height(Length::Fixed(130.0));

        let knob_row = row![ccw_btn, knob, cw_btn]
            .spacing(12)
            .align_y(Alignment::Center);

        let keys_row1 = row![
            console_key("NAV", CarKey::Nav, "BTN: NAV"),
            console_key("HOME", CarKey::Home, "BTN: HOME"),
            console_key("MUSIC", CarKey::Music, "BTN: MUSIC"),
        ]
        .spacing(6);

        let keys_row2 = row![
            console_key("BACK", CarKey::Back, "BTN: BACK"),
            console_key("FAV", CarKey::Favorites, "BTN: FAVORITES"),
        ]
        .spacing(6);

        container(
            column![
                header,
                container(knob_row)
                    .width(Length::Fill)
                    .center_x(Length::Fill),
                column![keys_row1, keys_row2].spacing(6),
            ]
            .spacing(9),
        )
        .width(Length::Fixed(RIGHT_DECK_W))
        .height(Length::Fixed(256.0))
        .padding(12)
        .style(theme::card_style)
        .into()
    }

    fn view_volume_card(&self) -> Element<'_, Message> {
        let muted = self.snap.has_flag(MzdFlags::MUTED);
        let stream_label = match AudioStream::try_from(self.snap.active_stream) {
            Ok(AudioStream::Media) => "MEDIA",
            Ok(AudioStream::Nav) => "NAV",
            Ok(AudioStream::Voice) => "VOICE",
            Ok(AudioStream::Call) => "CALL",
            Ok(AudioStream::Chime) => "CHIME",
            Err(_) => "MEDIA",
        };
        let (badge_txt, badge_bg, badge_border, badge_col) = if muted {
            (
                "MUTED",
                theme::SLATE_QUIESCENT_BG,
                SLATE_QUIESCENT,
                TEXT_PRIMARY,
            )
        } else {
            match AudioStream::try_from(self.snap.active_stream) {
                Ok(AudioStream::Call) => (
                    stream_label,
                    Color::from_rgba(0.07, 0.35, 0.24, 0.55),
                    EMERALD,
                    EMERALD,
                ),
                _ => (
                    stream_label,
                    Color::from_rgba(0.09, 0.25, 0.42, 0.55),
                    SAPPHIRE,
                    SAPPHIRE,
                ),
            }
        };

        let knob = canvas(VolumeKnob {
            volume: self.snap.volume,
            max_volume: self.snap.max_volume,
            muted,
            angle_steps: self.vol_angle_steps,
        })
        .width(Length::Fixed(76.0))
        .height(Length::Fixed(76.0));

        let fill_pct =
            (perceptual_volume_fill(self.snap.volume, self.snap.max_volume) * 100.0).round() as u16;
        let fill_pct = fill_pct.min(100);
        let bar_color = if muted { SLATE_QUIESCENT } else { SAPPHIRE };

        let bar_inner: Element<'_, Message> = if fill_pct == 0 {
            space().into()
        } else if fill_pct >= 100 {
            container(space())
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::volume_fill_style(bar_color))
                .into()
        } else {
            row![
                container(space())
                    .width(Length::FillPortion(fill_pct))
                    .height(Length::Fill)
                    .style(theme::volume_fill_style(bar_color)),
                space().width(Length::FillPortion(100 - fill_pct)),
            ]
            .into()
        };

        let vol_bar = container(bar_inner)
            .width(Length::Fill)
            .height(Length::Fixed(6.0))
            .style(theme::volume_track_style);

        let vol_buttons = row![
            button(
                text("−")
                    .size(14.0)
                    .font(FONT_BOLD)
                    .wrapping(text::Wrapping::None)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center()
            )
            .width(Length::FillPortion(2))
            .height(Length::Fixed(26.0))
            .padding(0)
            .style(theme::console_key_style)
            .on_press(Message::VolumeRotary(-1)),
            button(
                text(if muted { "UNMUTE" } else { "MUTE" })
                    .size(10.0)
                    .font(FONT_SEMIBOLD)
                    .wrapping(text::Wrapping::None)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center()
            )
            .width(Length::FillPortion(3))
            .height(Length::Fixed(26.0))
            .padding(0)
            .style(theme::mute_button_style(muted))
            .on_press(Message::MuteTap),
            button(
                text("+")
                    .size(14.0)
                    .font(FONT_BOLD)
                    .wrapping(text::Wrapping::None)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center()
            )
            .width(Length::FillPortion(2))
            .height(Length::Fixed(26.0))
            .padding(0)
            .style(theme::console_key_style)
            .on_press(Message::VolumeRotary(1)),
        ]
        .spacing(5);

        let vol_readout = row![
            text(format!("{:02}", self.snap.volume))
                .size(15.0)
                .font(FONT_MONO_BOLD)
                .wrapping(text::Wrapping::None)
                .color(if muted { SLATE_QUIESCENT } else { TEXT_PRIMARY }),
            text(format!("/{}", self.snap.max_volume))
                .size(11.0)
                .font(FONT_MONO)
                .wrapping(text::Wrapping::None)
                .color(TEXT_MUTED),
        ]
        .spacing(1)
        .align_y(Alignment::Center);

        let right_info = column![
            row![
                text("VOLUME")
                    .size(10.5)
                    .font(FONT_SEMIBOLD)
                    .wrapping(text::Wrapping::None)
                    .color(TEXT_SECONDARY),
                space::horizontal(),
                vol_readout,
                badge_pill(
                    badge_txt.to_string(),
                    None,
                    badge_bg,
                    badge_border,
                    badge_col,
                ),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
            vol_bar,
            vol_buttons,
        ]
        .spacing(8)
        .width(Length::Fill);

        container(
            row![knob, right_info]
                .spacing(12)
                .align_y(Alignment::Center),
        )
        .width(Length::Fixed(RIGHT_DECK_W))
        .height(Length::Fixed(102.0))
        .padding(Padding::from([10.0, 12.0]))
        .style(theme::card_style)
        .into()
    }

    fn view_vehicle_card(&self) -> Element<'_, Message> {
        let rev_on = self.snap.is_reverse();
        let night_on = self.snap.is_night_mode();
        let acc_on = self.snap.is_acc_on();

        let header = row![
            text("VEHICLE SIGNALS")
                .size(11.0)
                .font(FONT_SEMIBOLD)
                .color(TEXT_SECONDARY),
            space::horizontal(),
            text(if rev_on { "GEAR R" } else { "READY" })
                .size(9.5)
                .font(FONT_MONO_BOLD)
                .color(if rev_on { RED_FAULT } else { TEXT_MUTED }),
        ]
        .align_y(Alignment::Center);

        let rev_cell = signal_toggle_cell(
            "REV",
            rev_on,
            if rev_on { Some(RED_FAULT) } else { None },
            RED_DEEP,
            RED_FAULT,
            BG_WELL,
            BORDER_KEY,
            Message::SetReverse,
        );

        let night_cell = signal_toggle_cell(
            "NIGHT",
            night_on,
            if night_on { Some(INDIGO_NIGHT) } else { None },
            INDIGO_NIGHT_BG,
            INDIGO_NIGHT,
            BG_WELL,
            BORDER_KEY,
            Message::SetNight,
        );

        let acc_cell = signal_toggle_cell(
            "ACC",
            acc_on,
            if acc_on { Some(EMERALD) } else { Some(AMBER) },
            EMERALD_DEEP,
            EMERALD,
            AMBER_DEEP,
            AMBER,
            Message::SetAcc,
        );

        let (cam_lbl, cam_accent, cam_tinted) = match self.snap.camera_sig_state {
            2 => ("LOCK", EMERALD, true),
            1 => ("NO SIG", RED_FAULT, true),
            _ => ("AUTO", SLATE_QUIESCENT, false),
        };
        let cam_btn = button(
            row![
                text("CAM")
                    .size(11.0)
                    .font(FONT_SEMIBOLD)
                    .wrapping(text::Wrapping::None)
                    .color(TEXT_PRIMARY),
                space::horizontal(),
                container(space())
                    .width(Length::Fixed(6.0))
                    .height(Length::Fixed(6.0))
                    .style(theme::dot_style(cam_accent)),
                text(cam_lbl)
                    .size(10.0)
                    .font(FONT_MONO_BOLD)
                    .wrapping(text::Wrapping::None)
                    .color(cam_accent),
            ]
            .spacing(5)
            .height(Length::Fill)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .height(Length::Fixed(32.0))
        .padding(Padding::from([0.0, 9.0]))
        .style(theme::cam_cycle_button_style(cam_accent, cam_tinted))
        .on_press(Message::CycleCamera);

        let grid = column![
            row![rev_cell, night_cell].spacing(8),
            row![acc_cell, cam_btn].spacing(8),
        ]
        .spacing(7);

        let steer_deg = (f32::from(self.snap.steering_deg_x10) * 0.1).round() as i32;
        let steer_deg = steer_deg.clamp(-45, 45);
        let steer_txt = if steer_deg == 0 {
            "0°".to_string()
        } else {
            format!("{steer_deg:+}°")
        };
        let mut steer_header = row![
            text("STEERING")
                .size(10.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(TEXT_SECONDARY),
            space::horizontal(),
            text(steer_txt)
                .size(12.0)
                .font(FONT_MONO_BOLD)
                .wrapping(text::Wrapping::None)
                .color(if steer_deg == 0 {
                    TEXT_PRIMARY
                } else {
                    SAPPHIRE
                }),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        if steer_deg != 0 {
            steer_header = steer_header.push(
                button(
                    text("0°")
                        .size(9.5)
                        .font(FONT_MONO_BOLD)
                        .wrapping(text::Wrapping::None),
                )
                .padding(Padding::from([2.0, 6.0]))
                .style(theme::ghost_chip_button_style)
                .on_press(Message::ResetSteering),
            );
        }

        let steer_slider = slider(-45..=45, steer_deg, Message::SetSteering)
            .step(1)
            .width(Length::Fill)
            .style(theme::steering_slider_style);

        let steer_ticks = row![
            text("-45°").size(9.5).font(FONT_MONO).color(TEXT_MUTED),
            space::horizontal(),
            text("0°").size(9.5).font(FONT_MONO).color(TEXT_MUTED),
            space::horizontal(),
            text("+45°").size(9.5).font(FONT_MONO).color(TEXT_MUTED),
        ];

        container(
            column![
                header,
                grid,
                column![steer_header, steer_slider, steer_ticks].spacing(3),
            ]
            .spacing(8),
        )
        .width(Length::Fixed(RIGHT_DECK_W))
        .height(Length::Fixed(176.0))
        .padding(Padding::from([10.0, 12.0]))
        .style(theme::card_style)
        .into()
    }

    fn view_screenshot_button(&self) -> Element<'_, Message> {
        let keycap = container(
            text("S")
                .size(10.5)
                .font(FONT_MONO_BOLD)
                .wrapping(text::Wrapping::None)
                .color(Color::WHITE),
        )
        .padding(Padding::from([2.0, 6.0]))
        .style(theme::keycap_style);

        button(
            row![
                text("Save 800×480 PNG")
                    .size(12.5)
                    .font(FONT_SEMIBOLD)
                    .wrapping(text::Wrapping::None)
                    .color(Color::WHITE),
                space::horizontal(),
                keycap,
            ]
            .height(Length::Fill)
            .align_y(Alignment::Center),
        )
        .width(Length::Fixed(RIGHT_DECK_W))
        .height(Length::Fixed(38.0))
        .padding(Padding::from([0.0, 14.0]))
        .style(theme::primary_action_style)
        .on_press(Message::SaveScreenshot)
        .into()
    }
}

fn console_key<'a>(label: &'static str, key: CarKey, toast: &'static str) -> Element<'a, Message> {
    button(
        text(label)
            .size(11.0)
            .font(FONT_SEMIBOLD)
            .wrapping(text::Wrapping::None)
            .width(Length::Fill)
            .height(Length::Fill)
            .center(),
    )
    .width(Length::Fill)
    .height(Length::Fixed(30.0))
    .padding(0)
    .style(theme::console_key_style)
    .on_press(Message::ButtonTap(key, toast))
    .into()
}

#[allow(clippy::too_many_arguments)]
fn signal_toggle_cell<'a>(
    label: &'static str,
    is_on: bool,
    cell_accent: Option<Color>,
    on_bg: Color,
    on_border: Color,
    off_bg: Color,
    off_border: Color,
    on_toggle: fn(bool) -> Message,
) -> Element<'a, Message> {
    let sw = toggler(is_on)
        .on_toggle(on_toggle)
        .size(17.0)
        .style(theme::signal_toggler_style(
            on_bg, on_border, off_bg, off_border,
        ));

    container(
        row![
            text(label)
                .size(11.0)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(TEXT_PRIMARY),
            space::horizontal(),
            sw,
        ]
        .height(Length::Fill)
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .height(Length::Fixed(32.0))
    .align_y(Vertical::Center)
    .padding(Padding::from([0.0, 9.0]))
    .style(theme::signal_cell_style(cell_accent))
    .into()
}

fn badge_pill<'a>(
    label: String,
    dot_color: Option<Color>,
    bg: Color,
    border_col: Color,
    text_col: Color,
) -> Element<'a, Message> {
    let mut content = row![].spacing(5).align_y(Alignment::Center);
    if let Some(dc) = dot_color {
        content = content.push(
            container(space())
                .width(Length::Fixed(6.0))
                .height(Length::Fixed(6.0))
                .style(theme::dot_style(dc)),
        );
    }
    content = content.push(
        text(label)
            .size(9.5)
            .font(FONT_MONO_BOLD)
            .wrapping(text::Wrapping::None)
            .color(text_col),
    );
    container(content)
        .padding(Padding::from([2.0, 7.0]))
        .style(theme::badge_pill_style(bg, border_col))
        .into()
}

fn telemetry_chip<'a>(
    label: &'static str,
    value: String,
    val_color: Color,
    border_accent: Option<Color>,
) -> Element<'a, Message> {
    container(
        row![
            text(label)
                .size(9.5)
                .font(FONT_SEMIBOLD)
                .wrapping(text::Wrapping::None)
                .color(TEXT_MUTED),
            text(value)
                .size(11.0)
                .font(FONT_MONO_BOLD)
                .wrapping(text::Wrapping::None)
                .color(val_color),
        ]
        .spacing(5)
        .align_y(Alignment::Center),
    )
    .padding(Padding::from([3.0, 7.0]))
    .style(theme::telemetry_chip_style(border_accent))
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
        key::Code::Escape => Some(Message::Quit),
        key::Code::KeyS if modifiers.shift() => Some(Message::SaveBenchScreenshot),
        key::Code::KeyS => Some(Message::SaveScreenshot),
        key::Code::KeyR => Some(Message::ToggleReverse),
        key::Code::KeyN => Some(Message::ToggleNight),
        key::Code::KeyA => Some(Message::ToggleAcc),
        key::Code::KeyH => Some(Message::ButtonTap(CarKey::Home, "BTN: HOME")),
        key::Code::KeyM => Some(Message::MuteTap),
        key::Code::Backspace => Some(Message::ButtonTap(CarKey::Back, "BTN: BACK")),
        key::Code::Enter | key::Code::Space => {
            Some(Message::ButtonTap(CarKey::CommanderPush, "CMD: PUSH"))
        }
        key::Code::ArrowUp => Some(Message::ButtonTap(CarKey::CommanderUp, "CMD: UP")),
        key::Code::ArrowDown => Some(Message::ButtonTap(CarKey::CommanderDown, "CMD: DOWN")),
        key::Code::ArrowLeft => Some(Message::ButtonTap(CarKey::CommanderLeft, "CMD: LEFT")),
        key::Code::ArrowRight => Some(Message::ButtonTap(CarKey::CommanderRight, "CMD: RIGHT")),
        key::Code::BracketLeft => Some(Message::CommanderRotary(-1)),
        key::Code::BracketRight => Some(Message::CommanderRotary(1)),
        key::Code::Minus => Some(Message::VolumeRotary(-1)),
        key::Code::Equal => Some(Message::VolumeRotary(1)),
        _ => None,
    }
}

struct ShmWatchConfig {
    run_dir: PathBuf,
    transient_active: Arc<AtomicBool>,
}

impl std::hash::Hash for ShmWatchConfig {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.run_dir.hash(state);
    }
}

fn shm_watch_subscription(
    run_dir: PathBuf,
    transient_active: Arc<AtomicBool>,
) -> Subscription<Message> {
    Subscription::run_with(
        ShmWatchConfig {
            run_dir,
            transient_active,
        },
        shm_watch_stream,
    )
}

/// Event-driven SHM watcher: checks lock-free `state.shm` / `display.shm` sequence counters
/// every 16 ms (~5 ns atomic loads) and ONLY wakes `iced` when SHM state, guest framebuffer,
/// `healthy` status, or a transient toast/touch ripple actually needs a UI update.
fn shm_watch_stream(cfg: &ShmWatchConfig) -> impl Stream<Item = Message> + use<> {
    let run_dir = cfg.run_dir.clone();
    let transient_active = Arc::clone(&cfg.transient_active);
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
                    let mut poll_count: u8 = 0;

                    while !stop_bg.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(16));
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
                        let healthy = if !last_healthy || poll_count.is_multiple_of(15) {
                            check_healthy_file(&run_dir)
                        } else {
                            last_healthy
                        };

                        let changed = s_seq != last_state_seq
                            || d_seq != last_disp_seq
                            || healthy != last_healthy;
                        if changed || transient_active.load(Ordering::Acquire) {
                            last_state_seq = s_seq;
                            last_disp_seq = d_seq;
                            last_healthy = healthy;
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
pub fn run_gui(opts: GuiOptions<'_>) -> Result<(), String> {
    let run_dir = opts.run_dir.to_path_buf();
    let guest_id = opts.guest_id.to_string();
    let _display_host_ref = opts.display_host;

    iced::application(
        move || MzdVmGui::boot(run_dir.clone(), guest_id.clone()),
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
    use crate::gui::widgets::{
        CommanderZone, accumulate_scroll_steps, commander_hit_zone, map_point_to_cmu,
        perceptual_volume_fill,
    };
    use iced::Point;
    use iced::mouse::ScrollDelta;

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
    fn screen_touch_mapping_clamps_and_scales_across_hidpi_sizes() {
        let size = Size::new(800.0, 480.0);
        assert_eq!(map_point_to_cmu(Point::new(0.0, 0.0), size), (0, 0));
        assert_eq!(map_point_to_cmu(Point::new(400.0, 240.0), size), (400, 240));
        assert_eq!(map_point_to_cmu(Point::new(800.0, 480.0), size), (799, 479));
        assert_eq!(map_point_to_cmu(Point::new(-50.0, 999.0), size), (0, 479));

        // Scaled viewport preserves exact 800x480 coordinate space
        let scaled = Size::new(400.0, 240.0);
        assert_eq!(
            map_point_to_cmu(Point::new(200.0, 120.0), scaled),
            (400, 240)
        );
    }

    #[test]
    fn commander_hit_test_distinguishes_center_four_directions_and_outside() {
        let c = Point::new(65.0, 65.0);
        let r = 60.0;
        assert_eq!(
            commander_hit_zone(Point::new(65.0, 65.0), c, r),
            Some(CommanderZone::CenterPush)
        );
        assert_eq!(
            commander_hit_zone(Point::new(65.0, 20.0), c, r),
            Some(CommanderZone::Up)
        );
        assert_eq!(
            commander_hit_zone(Point::new(65.0, 110.0), c, r),
            Some(CommanderZone::Down)
        );
        assert_eq!(
            commander_hit_zone(Point::new(20.0, 65.0), c, r),
            Some(CommanderZone::Left)
        );
        assert_eq!(
            commander_hit_zone(Point::new(110.0, 65.0), c, r),
            Some(CommanderZone::Right)
        );
        assert_eq!(commander_hit_zone(Point::new(0.0, 0.0), c, r), None);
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
            Some(Message::Quit)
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
        // Native OS shortcuts (Cmd+Q / Cmd+H / Ctrl+C) must never be intercepted.
        assert!(
            map_keyboard_shortcut(&key_press(key::Code::KeyH, keyboard::Modifiers::COMMAND))
                .is_none()
        );
        assert!(
            map_keyboard_shortcut(&key_press(key::Code::KeyS, keyboard::Modifiers::CTRL)).is_none()
        );
    }

    #[test]
    fn all_theme_styles_have_zero_shadow_for_tiny_skia_wayland_damage_safety() {
        let t = theme::obsidian_theme();
        let container_styles = [
            theme::chassis_style(&t),
            theme::bezel_style(&t),
            theme::screen_well_style(&t),
            theme::card_style(&t),
            theme::signal_cell_style(Some(SAPPHIRE))(&t),
            theme::badge_pill_style(BG_SURFACE, BORDER_KEY)(&t),
            theme::dot_style(EMERALD)(&t),
            theme::telemetry_chip_style(Some(RED_FAULT))(&t),
            theme::keycap_style(&t),
            theme::volume_track_style(&t),
            theme::volume_fill_style(SAPPHIRE)(&t),
        ];
        for st in container_styles {
            assert_eq!(
                st.shadow.color.a, 0.0,
                "iced_tiny_skia 0.14 quad shadows draw unclipped on Wayland partial damage"
            );
        }

        let statuses = [
            button::Status::Active,
            button::Status::Hovered,
            button::Status::Pressed,
            button::Status::Disabled,
        ];
        for s in statuses {
            assert_eq!(theme::console_key_style(&t, s).shadow.color.a, 0.0);
            assert_eq!(theme::mute_button_style(false)(&t, s).shadow.color.a, 0.0);
            assert_eq!(theme::mute_button_style(true)(&t, s).shadow.color.a, 0.0);
            assert_eq!(
                theme::cam_cycle_button_style(EMERALD, true)(&t, s)
                    .shadow
                    .color
                    .a,
                0.0
            );
            assert_eq!(theme::ghost_chip_button_style(&t, s).shadow.color.a, 0.0);
            assert_eq!(theme::primary_action_style(&t, s).shadow.color.a, 0.0);
        }
    }
}
