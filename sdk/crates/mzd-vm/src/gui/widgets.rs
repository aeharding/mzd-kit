// SPDX-License-Identifier: GPL-3.0-or-later
//! Anti-aliased HiDPI `iced::widget::canvas` hardware controls for `mzd-vm --gui`:
//! - [`ScreenTouchOverlay`]: 1:1 `800×480` CMU touch forwarding (`Down`/`Move`/`Up`) + touch ripple + scroll-wheel rotary
//! - [`CommanderKnob`]: Machined aluminum Mazda Connect Commander rotary dial (scroll rotate, 4-way tilt, center push)
//! - [`VolumeKnob`]: Machined mini Volume rotary dial with perceptual `powf(0.68)` radial arc gauge & push-to-mute

use super::Message;
use super::theme::{BG_WELL, FONT_SEMIBOLD, SAPPHIRE, SLATE_QUIESCENT, TEXT_PRIMARY};
use crate::render::{CMU_H, CMU_W};
use iced::alignment::Vertical;
use iced::mouse::{self, ScrollDelta};
use iced::widget::canvas::{
    self, Action, Event, Frame, Geometry, LineCap, LineJoin, Path, Stroke, Text, gradient, path,
};
use iced::widget::text::Alignment as TextAlign;
use iced::{Color, Pixels, Point, Radians, Rectangle, Renderer, Size, Theme};
use mzd_protocol::CarKey;
use std::cell::Cell;
use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI, TAU};
use std::time::{Duration, Instant};

const TOUCH_RIPPLE_DURATION: Duration = Duration::from_millis(320);

/// Interactive zone of the virtual Mazda Commander dial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommanderZone {
    CenterPush,
    Up,
    Down,
    Left,
    Right,
}

impl CommanderZone {
    pub const fn car_key(self) -> CarKey {
        match self {
            CommanderZone::CenterPush => CarKey::CommanderPush,
            CommanderZone::Up => CarKey::CommanderUp,
            CommanderZone::Down => CarKey::CommanderDown,
            CommanderZone::Left => CarKey::CommanderLeft,
            CommanderZone::Right => CarKey::CommanderRight,
        }
    }

    pub const fn toast_label(self) -> &'static str {
        match self {
            CommanderZone::CenterPush => "CMD: PUSH",
            CommanderZone::Up => "CMD: UP",
            CommanderZone::Down => "CMD: DOWN",
            CommanderZone::Left => "CMD: LEFT",
            CommanderZone::Right => "CMD: RIGHT",
        }
    }
}

/// Map a point inside a display widget rectangle to clamped `0..799 × 0..479` CMU touch coordinates.
pub fn map_point_to_cmu(local: Point, size: Size) -> (i16, i16) {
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
pub fn accumulate_scroll_steps(accum: &mut f32, delta: ScrollDelta) -> i16 {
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

/// Hit-test a local point relative to a Commander dial center `(center, outer_radius)`.
pub fn commander_hit_zone(local: Point, center: Point, outer_radius: f32) -> Option<CommanderZone> {
    let dx = local.x - center.x;
    let dy = local.y - center.y;
    let dist_sq = dx * dx + dy * dy;
    if outer_radius <= 0.0 || dist_sq > outer_radius * outer_radius {
        return None;
    }
    let inner_r = outer_radius * 0.44;
    if dist_sq <= inner_r * inner_r {
        Some(CommanderZone::CenterPush)
    } else if dx.abs() > dy.abs() {
        if dx < 0.0 {
            Some(CommanderZone::Left)
        } else {
            Some(CommanderZone::Right)
        }
    } else if dy < 0.0 {
        Some(CommanderZone::Up)
    } else {
        Some(CommanderZone::Down)
    }
}

/// Perceptual volume bar fill (`docs/mazda-ux-invariants.md` Section 1):
/// `vis = norm.powf(0.68)`, preserving exact `0.0 -> 0.0` and `1.0 -> 1.0`.
pub fn perceptual_volume_fill(volume: u8, max_volume: u8) -> f32 {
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

// ---------------------------------------------------------------------------
// 1. Live 800x480 Screen Touch & Ripple Overlay
// ---------------------------------------------------------------------------

pub struct ScreenTouchOverlay {
    pub last_touch: Option<(i16, i16, Instant)>,
    pub touch_active: bool,
}

#[derive(Default)]
pub struct ScreenOverlayState {
    dragging: bool,
    scroll_accum: f32,
}

impl canvas::Program<Message> for ScreenTouchOverlay {
    type State = ScreenOverlayState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        let Event::Mouse(mouse_event) = event else {
            return None;
        };

        match *mouse_event {
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let local = cursor.position_in(bounds)?;
                state.dragging = true;
                let (x, y) = map_point_to_cmu(local, bounds.size());
                Some(Action::publish(Message::ScreenTouchDown(x, y)).and_capture())
            }
            mouse::Event::CursorMoved { .. } if state.dragging => {
                let pos = cursor.position()?;
                let local = Point::new(pos.x - bounds.x, pos.y - bounds.y);
                let (x, y) = map_point_to_cmu(local, bounds.size());
                Some(Action::publish(Message::ScreenTouchMove(x, y)).and_capture())
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) if state.dragging => {
                state.dragging = false;
                let local = cursor.position().map_or(Point::ORIGIN, |pos| {
                    Point::new(pos.x - bounds.x, pos.y - bounds.y)
                });
                let (x, y) = map_point_to_cmu(local, bounds.size());
                Some(Action::publish(Message::ScreenTouchUp(x, y)).and_capture())
            }
            mouse::Event::WheelScrolled { delta } if cursor.is_over(bounds) => {
                let steps = accumulate_scroll_steps(&mut state.scroll_accum, delta);
                if steps != 0 {
                    Some(Action::publish(Message::CommanderRotary(steps)).and_capture())
                } else {
                    Some(Action::capture())
                }
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let Some((tx, ty, at)) = self.last_touch else {
            return Vec::new();
        };
        let elapsed = at.elapsed();
        if !self.touch_active && elapsed >= TOUCH_RIPPLE_DURATION {
            return Vec::new();
        }

        let mut frame = Frame::new(renderer, bounds.size());
        let progress = if self.touch_active {
            0.22
        } else {
            (elapsed.as_secs_f32() / TOUCH_RIPPLE_DURATION.as_secs_f32()).clamp(0.0, 1.0)
        };
        let fade = (1.0 - progress).clamp(0.0, 1.0);
        let cx = (f32::from(tx) + 0.5) * bounds.width / (CMU_W as f32);
        let cy = (f32::from(ty) + 0.5) * bounds.height / (CMU_H as f32);
        let center = Point::new(cx, cy);

        // Expanding luminous sapphire halo
        let halo_r = 10.0 + progress * 14.0;
        frame.fill(
            &Path::circle(center, halo_r),
            Color::from_rgba(SAPPHIRE.r, SAPPHIRE.g, SAPPHIRE.b, 0.14 * fade),
        );
        frame.stroke(
            &Path::circle(center, halo_r),
            Stroke::default()
                .with_width(2.0)
                .with_color(Color::from_rgba(
                    SAPPHIRE.r,
                    SAPPHIRE.g,
                    SAPPHIRE.b,
                    0.85 * fade,
                )),
        );
        // Crisp touch point core
        frame.fill(
            &Path::circle(center, 3.8),
            Color::from_rgba(1.0, 1.0, 1.0, 0.92 * fade),
        );

        vec![frame.into_geometry()]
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

// ---------------------------------------------------------------------------
// 2. Anti-Aliased Vector Mazda Commander Rotary Knob
// ---------------------------------------------------------------------------

pub struct CommanderKnob {
    pub angle_steps: i32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CommanderCacheKey {
    angle_steps: i32,
    hovered: Option<CommanderZone>,
    pressed: Option<CommanderZone>,
}

#[derive(Default)]
pub struct CommanderKnobState {
    hovered_zone: Option<CommanderZone>,
    pressed_zone: Option<CommanderZone>,
    scroll_accum: f32,
    cache: canvas::Cache,
    last_cache_key: Cell<Option<CommanderCacheKey>>,
}

impl canvas::Program<Message> for CommanderKnob {
    type State = CommanderKnobState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        let Event::Mouse(mouse_event) = event else {
            return None;
        };
        let center = Point::new(bounds.width * 0.5, bounds.height * 0.5);
        let outer_r = (bounds.width.min(bounds.height) * 0.5 - 4.0).max(1.0);

        match *mouse_event {
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let local = cursor.position_in(bounds)?;
                let zone = commander_hit_zone(local, center, outer_r)?;
                state.pressed_zone = Some(zone);
                state.cache.clear();
                Some(Action::publish(Message::CommanderZoneTap(zone)).and_capture())
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) if state.pressed_zone.is_some() => {
                state.pressed_zone = None;
                state.cache.clear();
                Some(Action::request_redraw())
            }
            mouse::Event::CursorMoved { .. } => {
                let next = cursor
                    .position_in(bounds)
                    .and_then(|pt| commander_hit_zone(pt, center, outer_r));
                if next != state.hovered_zone {
                    state.hovered_zone = next;
                    state.cache.clear();
                    Some(Action::request_redraw())
                } else {
                    None
                }
            }
            mouse::Event::WheelScrolled { delta } if cursor.is_over(bounds) => {
                let steps = accumulate_scroll_steps(&mut state.scroll_accum, delta);
                if steps != 0 {
                    Some(Action::publish(Message::CommanderRotary(steps)).and_capture())
                } else {
                    Some(Action::capture())
                }
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let center_local = Point::new(bounds.width * 0.5, bounds.height * 0.5);
        let outer_r = (bounds.width.min(bounds.height) * 0.5 - 4.0).max(12.0);
        let hovered_zone = cursor
            .position_in(bounds)
            .and_then(|pt| commander_hit_zone(pt, center_local, outer_r));
        let key = CommanderCacheKey {
            angle_steps: self.angle_steps,
            hovered: hovered_zone,
            pressed: state.pressed_zone,
        };
        if state.last_cache_key.get() != Some(key) {
            state.cache.clear();
            state.last_cache_key.set(Some(key));
        }

        let geometry = state.cache.draw(renderer, bounds.size(), |frame| {
            let center = frame.center();
            let active_zone = state.pressed_zone.or(hovered_zone);

            // 1. Recessed console well shadow ring
            frame.fill(&Path::circle(center, outer_r + 2.5), BG_WELL);

            // 2. Machined outer anodized aluminum bevel
            let rim_grad = gradient::Linear::new(
                Point::new(center.x - outer_r, center.y - outer_r),
                Point::new(center.x + outer_r, center.y + outer_r),
            )
            .add_stop(0.0, Color::from_rgb(0.320, 0.376, 0.467))
            .add_stop(0.45, Color::from_rgb(0.165, 0.204, 0.275))
            .add_stop(1.0, Color::from_rgb(0.086, 0.110, 0.157));
            frame.fill(&Path::circle(center, outer_r), rim_grad);

            // 3. Dark matte tilt collar body
            let collar_r = outer_r * 0.90;
            let collar_grad = gradient::Linear::new(
                Point::new(center.x, center.y - collar_r),
                Point::new(center.x, center.y + collar_r),
            )
            .add_stop(0.0, Color::from_rgb(0.153, 0.192, 0.259))
            .add_stop(1.0, Color::from_rgb(0.090, 0.114, 0.161));
            frame.fill(&Path::circle(center, collar_r), collar_grad);

            // 4. Rotating radial knurling ticks (36 fine detents along the aluminum grip)
            let rot_rad = (self.angle_steps as f32) * (TAU / 24.0);
            let knurl_r0 = outer_r * 0.905;
            let knurl_r1 = outer_r * 0.988;
            let tick_stroke = Stroke::default()
                .with_width(1.1)
                .with_color(Color::from_rgba(0.82, 0.89, 0.97, 0.28));
            for idx in 0..36 {
                let theta = rot_rad + (idx as f32) * (TAU / 36.0);
                let (s, c) = theta.sin_cos();
                let p0 = Point::new(center.x + c * knurl_r0, center.y + s * knurl_r0);
                let p1 = Point::new(center.x + c * knurl_r1, center.y + s * knurl_r1);
                frame.stroke(&Path::line(p0, p1), tick_stroke);
            }

            // Subtle machined chamfer hairline separating knurled ring from tilt collar
            frame.stroke(
                &Path::circle(center, collar_r),
                Stroke::default()
                    .with_width(1.0)
                    .with_color(Color::from_rgba(0.65, 0.75, 0.88, 0.22)),
            );

            // Subtle 45-degree quadrant dividers etched into the matte tilt collar
            let div_r0 = outer_r * 0.50;
            let div_r1 = outer_r * 0.84;
            let div_stroke = Stroke::default()
                .with_width(1.0)
                .with_color(Color::from_rgba(0.50, 0.60, 0.74, 0.16));
            for q in 0..4 {
                let theta = FRAC_PI_4 + (q as f32) * FRAC_PI_2;
                let (s, c) = theta.sin_cos();
                frame.stroke(
                    &Path::line(
                        Point::new(center.x + c * div_r0, center.y + s * div_r0),
                        Point::new(center.x + c * div_r1, center.y + s * div_r1),
                    ),
                    div_stroke,
                );
            }

            // 5. Highlight active 4-way tilt arc when hovering or pressing a directional sector
            if let Some(zone) = active_zone
                && zone != CommanderZone::CenterPush
            {
                let mid_angle = match zone {
                    CommanderZone::Right => 0.0,
                    CommanderZone::Down => FRAC_PI_2,
                    CommanderZone::Left => PI,
                    CommanderZone::Up => -FRAC_PI_2,
                    CommanderZone::CenterPush => 0.0,
                };
                let arc_path = Path::new(|b| {
                    b.arc(path::Arc {
                        center,
                        radius: outer_r * 0.86,
                        start_angle: Radians(mid_angle - FRAC_PI_4 * 0.82),
                        end_angle: Radians(mid_angle + FRAC_PI_4 * 0.82),
                    });
                });
                let alpha = if state.pressed_zone == Some(zone) {
                    0.95
                } else {
                    0.55
                };
                frame.stroke(
                    &arc_path,
                    Stroke::default()
                        .with_width(3.0)
                        .with_line_cap(LineCap::Round)
                        .with_color(Color::from_rgba(SAPPHIRE.r, SAPPHIRE.g, SAPPHIRE.b, alpha)),
                );
            }

            // 6. Crisp etched 4-way directional chevrons
            let chev_dist = outer_r * 0.67;
            let dirs = [
                (CommanderZone::Up, 0.0, -1.0),
                (CommanderZone::Down, 0.0, 1.0),
                (CommanderZone::Left, -1.0, 0.0),
                (CommanderZone::Right, 1.0, 0.0),
            ];
            for (zone, ux, uy) in dirs {
                let tip = Point::new(
                    center.x + ux * (chev_dist + 4.0),
                    center.y + uy * (chev_dist + 4.0),
                );
                let perp_x = -uy * 4.5;
                let perp_y = ux * 4.5;
                let base = Point::new(
                    center.x + ux * (chev_dist - 2.0),
                    center.y + uy * (chev_dist - 2.0),
                );
                let chev = Path::new(|b| {
                    b.move_to(Point::new(base.x - perp_x, base.y - perp_y));
                    b.line_to(tip);
                    b.line_to(Point::new(base.x + perp_x, base.y + perp_y));
                });
                let col = if active_zone == Some(zone) {
                    SAPPHIRE
                } else {
                    Color::from_rgba(0.74, 0.82, 0.92, 0.72)
                };
                frame.stroke(
                    &chev,
                    Stroke::default()
                        .with_width(1.85)
                        .with_line_cap(LineCap::Round)
                        .with_line_join(LineJoin::Round)
                        .with_color(col),
                );
            }

            // 7. Orbiting luminous sapphire rotary detent notch on the outer machined bezel
            //    (offset by -45° at step 0 and placed on the outer knurled ring so it never
            //    collides with any directional tilt chevron).
            let det_angle = rot_rad - FRAC_PI_4;
            let (ds, dc) = det_angle.sin_cos();
            let notch_p0 = Point::new(
                center.x + dc * (outer_r * 0.885),
                center.y + ds * (outer_r * 0.885),
            );
            let notch_p1 = Point::new(
                center.x + dc * (outer_r * 0.992),
                center.y + ds * (outer_r * 0.992),
            );
            frame.stroke(
                &Path::line(notch_p0, notch_p1),
                Stroke::default()
                    .with_width(4.8)
                    .with_line_cap(LineCap::Round)
                    .with_color(Color::from_rgba(SAPPHIRE.r, SAPPHIRE.g, SAPPHIRE.b, 0.28)),
            );
            frame.stroke(
                &Path::line(notch_p0, notch_p1),
                Stroke::default()
                    .with_width(2.4)
                    .with_line_cap(LineCap::Round)
                    .with_color(SAPPHIRE),
            );

            // 8. Recessed matte-obsidian center OK push cap
            let inner_r = outer_r * 0.44;
            let center_pressed = state.pressed_zone == Some(CommanderZone::CenterPush);
            let center_hovered = hovered_zone == Some(CommanderZone::CenterPush);
            let cap_grad = if center_pressed {
                gradient::Linear::new(
                    Point::new(center.x, center.y - inner_r),
                    Point::new(center.x, center.y + inner_r),
                )
                .add_stop(0.0, Color::from_rgb(0.090, 0.130, 0.200))
                .add_stop(1.0, Color::from_rgb(0.145, 0.215, 0.315))
            } else {
                gradient::Linear::new(
                    Point::new(center.x, center.y - inner_r),
                    Point::new(center.x, center.y + inner_r),
                )
                .add_stop(
                    0.0,
                    if center_hovered {
                        Color::from_rgb(0.220, 0.275, 0.365)
                    } else {
                        Color::from_rgb(0.180, 0.224, 0.302)
                    },
                )
                .add_stop(1.0, Color::from_rgb(0.102, 0.129, 0.180))
            };
            frame.fill(&Path::circle(center, inner_r), cap_grad);
            frame.stroke(
                &Path::circle(center, inner_r),
                Stroke::default()
                    .with_width(1.4)
                    .with_color(if center_pressed || center_hovered {
                        SAPPHIRE
                    } else {
                        Color::from_rgb(0.353, 0.427, 0.545)
                    }),
            );

            frame.fill_text(Text {
                content: "OK".to_string(),
                position: Point::new(center.x, center.y - 0.5),
                color: if center_pressed {
                    SAPPHIRE
                } else {
                    TEXT_PRIMARY
                },
                size: Pixels(12.5),
                font: FONT_SEMIBOLD,
                align_x: TextAlign::Center,
                align_y: Vertical::Center,
                ..Text::default()
            });
        });

        vec![geometry]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        let center = Point::new(bounds.width * 0.5, bounds.height * 0.5);
        let outer_r = (bounds.width.min(bounds.height) * 0.5 - 4.0).max(1.0);
        if cursor
            .position_in(bounds)
            .and_then(|pt| commander_hit_zone(pt, center, outer_r))
            .is_some()
        {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::default()
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Anti-Aliased Vector Mazda Mini Volume Knob (with Perceptual Arc Gauge)
// ---------------------------------------------------------------------------

pub struct VolumeKnob {
    pub volume: u8,
    pub max_volume: u8,
    pub muted: bool,
    pub angle_steps: i32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct VolumeCacheKey {
    volume: u8,
    max_volume: u8,
    muted: bool,
    angle_steps: i32,
    hovered: bool,
    pressed: bool,
}

#[derive(Default)]
pub struct VolumeKnobState {
    hovered: bool,
    pressed: bool,
    scroll_accum: f32,
    cache: canvas::Cache,
    last_cache_key: Cell<Option<VolumeCacheKey>>,
}

impl canvas::Program<Message> for VolumeKnob {
    type State = VolumeKnobState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        let Event::Mouse(mouse_event) = event else {
            return None;
        };
        let center = Point::new(bounds.width * 0.5, bounds.height * 0.5);
        let hit_r = (bounds.width.min(bounds.height) * 0.5 - 2.0).max(1.0);
        let over_knob = cursor.position_in(bounds).is_some_and(|p| {
            let dx = p.x - center.x;
            let dy = p.y - center.y;
            dx * dx + dy * dy <= hit_r * hit_r
        });

        match *mouse_event {
            mouse::Event::ButtonPressed(mouse::Button::Left) if over_knob => {
                state.pressed = true;
                state.cache.clear();
                Some(Action::publish(Message::MuteTap).and_capture())
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) if state.pressed => {
                state.pressed = false;
                state.cache.clear();
                Some(Action::request_redraw())
            }
            mouse::Event::CursorMoved { .. } => {
                if over_knob != state.hovered {
                    state.hovered = over_knob;
                    state.cache.clear();
                    Some(Action::request_redraw())
                } else {
                    None
                }
            }
            mouse::Event::WheelScrolled { delta } if cursor.is_over(bounds) => {
                let steps = accumulate_scroll_steps(&mut state.scroll_accum, delta);
                if steps != 0 {
                    Some(Action::publish(Message::VolumeRotary(steps)).and_capture())
                } else {
                    Some(Action::capture())
                }
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let center_local = Point::new(bounds.width * 0.5, bounds.height * 0.5);
        let outer_r = (bounds.width.min(bounds.height) * 0.5 - 4.0).max(12.0);
        let hovered = cursor.position_in(bounds).is_some_and(|p| {
            let dx = p.x - center_local.x;
            let dy = p.y - center_local.y;
            dx * dx + dy * dy <= outer_r * outer_r
        });
        let key = VolumeCacheKey {
            volume: self.volume,
            max_volume: self.max_volume,
            muted: self.muted,
            angle_steps: self.angle_steps,
            hovered,
            pressed: state.pressed,
        };
        if state.last_cache_key.get() != Some(key) {
            state.cache.clear();
            state.last_cache_key.set(Some(key));
        }

        let geometry = state.cache.draw(renderer, bounds.size(), |frame| {
            let center = frame.center();
            let arc_r = outer_r;
            let knob_r = outer_r * 0.76;

            // 1. 270-degree outer perceptual arc track (135° -> 405° clockwise)
            let start = PI * 0.75;
            let sweep = PI * 1.50;
            let bg_arc = Path::new(|b| {
                b.arc(path::Arc {
                    center,
                    radius: arc_r,
                    start_angle: Radians(start),
                    end_angle: Radians(start + sweep),
                });
            });
            frame.stroke(
                &bg_arc,
                Stroke::default()
                    .with_width(3.5)
                    .with_line_cap(LineCap::Round)
                    .with_color(Color::from_rgb(0.145, 0.180, 0.247)),
            );

            let fill_frac = perceptual_volume_fill(self.volume, self.max_volume);
            if fill_frac > 0.005 {
                // Quiescent Neutral Slate when muted — NEVER red (`docs/mazda-ux-invariants.md`)!
                let active_col = if self.muted {
                    SLATE_QUIESCENT
                } else {
                    SAPPHIRE
                };
                let val_arc = Path::new(|b| {
                    b.arc(path::Arc {
                        center,
                        radius: arc_r,
                        start_angle: Radians(start),
                        end_angle: Radians(start + sweep * fill_frac),
                    });
                });
                frame.stroke(
                    &val_arc,
                    Stroke::default()
                        .with_width(3.5)
                        .with_line_cap(LineCap::Round)
                        .with_color(active_col),
                );
            }

            // 2. Machined mini rotary body + rotating radial knurling ticks
            let body_grad = gradient::Linear::new(
                Point::new(center.x - knob_r, center.y - knob_r),
                Point::new(center.x + knob_r, center.y + knob_r),
            )
            .add_stop(0.0, Color::from_rgb(0.282, 0.337, 0.427))
            .add_stop(1.0, Color::from_rgb(0.098, 0.125, 0.176));
            frame.fill(&Path::circle(center, knob_r), body_grad);

            let rot_rad = (self.angle_steps as f32) * (TAU / 24.0);
            let knurl_r0 = knob_r * 0.85;
            let knurl_r1 = knob_r * 0.99;
            let knurl_stroke = Stroke::default()
                .with_width(1.0)
                .with_color(Color::from_rgba(0.82, 0.88, 0.96, 0.25));
            for idx in 0..24 {
                let theta = rot_rad + (idx as f32) * (TAU / 24.0);
                let (s, c) = theta.sin_cos();
                frame.stroke(
                    &Path::line(
                        Point::new(center.x + c * knurl_r0, center.y + s * knurl_r0),
                        Point::new(center.x + c * knurl_r1, center.y + s * knurl_r1),
                    ),
                    knurl_stroke,
                );
            }

            let cap_r = knob_r * 0.82;
            frame.fill(
                &Path::circle(center, cap_r),
                if state.pressed {
                    Color::from_rgb(0.067, 0.090, 0.133)
                } else if hovered {
                    Color::from_rgb(0.133, 0.169, 0.235)
                } else {
                    Color::from_rgb(0.086, 0.110, 0.157)
                },
            );
            frame.stroke(
                &Path::circle(center, cap_r),
                Stroke::default().with_width(1.1).with_color(if hovered {
                    if self.muted {
                        SLATE_QUIESCENT
                    } else {
                        SAPPHIRE
                    }
                } else {
                    Color::from_rgb(0.290, 0.353, 0.455)
                }),
            );

            // 3. Radial pointer tick synced with perceptual arc position
            let pointer_angle = start + sweep * fill_frac;
            let (ps, pc) = pointer_angle.sin_cos();
            let p0 = Point::new(
                center.x + pc * (cap_r * 0.50),
                center.y + ps * (cap_r * 0.50),
            );
            let p1 = Point::new(
                center.x + pc * (cap_r * 0.88),
                center.y + ps * (cap_r * 0.88),
            );
            frame.stroke(
                &Path::line(p0, p1),
                Stroke::default()
                    .with_width(2.2)
                    .with_line_cap(LineCap::Round)
                    .with_color(if self.muted {
                        SLATE_QUIESCENT
                    } else {
                        SAPPHIRE
                    }),
            );

            // 4. Center vector label (`MUTE` when muted, `VOL` otherwise)
            frame.fill_text(Text {
                content: if self.muted { "MUTE" } else { "VOL" }.to_string(),
                position: Point::new(center.x, center.y + 0.5),
                color: if self.muted {
                    SLATE_QUIESCENT
                } else {
                    TEXT_PRIMARY
                },
                size: Pixels(9.0),
                font: FONT_SEMIBOLD,
                align_x: TextAlign::Center,
                align_y: Vertical::Center,
                ..Text::default()
            });
        });

        vec![geometry]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if cursor.is_over(bounds) {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::default()
        }
    }
}
