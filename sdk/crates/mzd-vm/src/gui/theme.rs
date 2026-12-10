// SPDX-License-Identifier: GPL-3.0-or-later
//! Dark-obsidian automotive bench theme, semantic color tokens, and native `iced 0.14` styles.
//!
//! Follows the Mazda Connect Gen-1 semantic color discipline (`docs/mazda-ux-invariants.md`):
//! - Sacred Red (`RED_FAULT`) is reserved strictly for critical states / FMVSS 111 Reverse / camera fault.
//! - Mute uses Quiescent Neutral Slate (`SLATE_QUIESCENT`), never red.
//! - Sapphire (`SAPPHIRE`) drives primary focus, active audio, and interactive rings.
//! - Emerald (`EMERALD`) drives healthy / ACC-on / locked states.
//! - Amber (`AMBER`) drives caution / booting / ACC-off quiesce states.

use iced::border::{self, Radius};
use iced::font::{Family, Weight};
use iced::theme::Palette;
use iced::widget::{button, container, slider, toggler};
use iced::{Background, Border, Color, Font, Shadow, Theme, Vector};

// ---------------------------------------------------------------------------
// Palette Constants (Dark-Obsidian Automotive Instrument Surface)
// ---------------------------------------------------------------------------

pub const BG_CHASSIS: Color = Color::from_rgb(0.039, 0.051, 0.075); // #0A0D13
pub const BG_BEZEL: Color = Color::from_rgb(0.020, 0.027, 0.043); // #05070B
pub const BG_CARD: Color = Color::from_rgb(0.067, 0.086, 0.125); // #111620
pub const BG_SURFACE: Color = Color::from_rgb(0.098, 0.125, 0.176); // #19202D
pub const BG_SURFACE_HOVER: Color = Color::from_rgb(0.133, 0.169, 0.235); // #222B3C
pub const BG_SURFACE_PRESS: Color = Color::from_rgb(0.078, 0.102, 0.149); // #141A26
pub const BG_WELL: Color = Color::from_rgb(0.031, 0.043, 0.067); // #080B11

pub const BORDER_SUBTLE: Color = Color::from_rgb(0.129, 0.165, 0.231); // #212A3B
pub const BORDER_BEZEL: Color = Color::from_rgb(0.169, 0.212, 0.290); // #2B364A
pub const BORDER_KEY: Color = Color::from_rgb(0.200, 0.251, 0.341); // #334057

pub const TEXT_PRIMARY: Color = Color::from_rgb(0.945, 0.961, 0.980); // #F1F5FA
pub const TEXT_SECONDARY: Color = Color::from_rgb(0.678, 0.745, 0.843); // #ADBED7
pub const TEXT_MUTED: Color = Color::from_rgb(0.471, 0.545, 0.659); // #788BA8

// Semantic Accents (`docs/mazda-ux-invariants.md` Section 5)
pub const SAPPHIRE: Color = Color::from_rgb(0.490, 0.827, 0.988); // #7DD3FC
pub const SAPPHIRE_DEEP: Color = Color::from_rgb(0.118, 0.329, 0.569); // #1E5491
pub const SAPPHIRE_HOVER: Color = Color::from_rgb(0.161, 0.408, 0.686); // #2968AF
pub const SAPPHIRE_PRESS: Color = Color::from_rgb(0.094, 0.263, 0.459); // #184375

pub const INDIGO_NIGHT: Color = Color::from_rgb(0.498, 0.478, 0.961); // #7F7AF5
pub const INDIGO_NIGHT_BG: Color = Color::from_rgb(0.220, 0.204, 0.525); // #383486

pub const EMERALD: Color = Color::from_rgb(0.431, 0.906, 0.718); // #6EE7B7
pub const EMERALD_DEEP: Color = Color::from_rgb(0.075, 0.427, 0.298); // #136D4C

pub const AMBER: Color = Color::from_rgb(0.988, 0.827, 0.302); // #FCD34D
pub const AMBER_DEEP: Color = Color::from_rgb(0.569, 0.353, 0.055); // #915A0E

pub const RED_FAULT: Color = Color::from_rgb(0.973, 0.443, 0.443); // #F87171
pub const RED_DEEP: Color = Color::from_rgb(0.690, 0.149, 0.169); // #B0262B

/// Quiescent Neutral Slate — used for Mute (never red!).
pub const SLATE_QUIESCENT: Color = Color::from_rgb(0.580, 0.639, 0.722); // #94A3B8
pub const SLATE_QUIESCENT_BG: Color = Color::from_rgb(0.165, 0.204, 0.267); // #2A3444

// ---------------------------------------------------------------------------
// Typography Constants
// ---------------------------------------------------------------------------

pub const FONT_MEDIUM: Font = Font {
    family: Family::SansSerif,
    weight: Weight::Medium,
    ..Font::DEFAULT
};

pub const FONT_SEMIBOLD: Font = Font {
    family: Family::SansSerif,
    weight: Weight::Semibold,
    ..Font::DEFAULT
};

pub const FONT_BOLD: Font = Font {
    family: Family::SansSerif,
    weight: Weight::Bold,
    ..Font::DEFAULT
};

pub const FONT_MONO: Font = Font::MONOSPACE;

pub const FONT_MONO_BOLD: Font = Font {
    family: Family::Monospace,
    weight: Weight::Semibold,
    ..Font::DEFAULT
};

// ---------------------------------------------------------------------------
// Application Custom Theme
// ---------------------------------------------------------------------------

pub fn obsidian_theme() -> Theme {
    Theme::custom(
        "MzdObsidian".to_string(),
        Palette {
            background: BG_CHASSIS,
            text: TEXT_PRIMARY,
            primary: SAPPHIRE,
            success: EMERALD,
            warning: AMBER,
            danger: RED_FAULT,
        },
    )
}

// ---------------------------------------------------------------------------
// Container Styles
// ---------------------------------------------------------------------------

pub fn chassis_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_CHASSIS)),
        text_color: Some(TEXT_PRIMARY),
        ..container::Style::default()
    }
}

pub fn bezel_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_BEZEL)),
        border: Border {
            color: BORDER_BEZEL,
            width: 1.5,
            radius: Radius::from(14.0),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.55),
            offset: Vector::new(0.0, 4.0),
            blur_radius: 14.0,
        },
        text_color: Some(TEXT_PRIMARY),
        snap: true,
    }
}

pub fn screen_well_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::BLACK)),
        border: Border {
            color: Color::from_rgb(0.110, 0.145, 0.204),
            width: 1.0,
            radius: Radius::from(4.0),
        },
        snap: true,
        ..container::Style::default()
    }
}

pub fn card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_CARD)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: Radius::from(12.0),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.30),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 8.0,
        },
        text_color: Some(TEXT_PRIMARY),
        snap: true,
    }
}

pub fn signal_cell_style(accent: Option<Color>) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| {
        let border_col = accent.map_or(BORDER_SUBTLE, |c| Color { a: 0.55, ..c });
        let bg_col = accent.map_or(BG_WELL, |c| {
            Color::from_rgba(
                BG_WELL.r + c.r * 0.10,
                BG_WELL.g + c.g * 0.10,
                BG_WELL.b + c.b * 0.10,
                1.0,
            )
        });
        container::Style {
            background: Some(Background::Color(bg_col)),
            border: Border {
                color: border_col,
                width: 1.0,
                radius: Radius::from(8.0),
            },
            text_color: Some(TEXT_PRIMARY),
            snap: true,
            ..container::Style::default()
        }
    }
}

pub fn badge_pill_style(bg: Color, border_col: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(bg)),
        border: Border {
            color: border_col,
            width: 1.0,
            radius: Radius::from(999.0),
        },
        snap: true,
        ..container::Style::default()
    }
}

pub fn dot_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(color)),
        border: Border {
            radius: Radius::from(999.0),
            ..Border::default()
        },
        snap: true,
        ..container::Style::default()
    }
}

pub fn telemetry_chip_style(accent: Option<Color>) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(BG_WELL)),
        border: Border {
            color: accent.map_or(BORDER_SUBTLE, |c| Color { a: 0.50, ..c }),
            width: 1.0,
            radius: Radius::from(6.0),
        },
        snap: true,
        ..container::Style::default()
    }
}

pub fn keycap_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(1.0, 1.0, 1.0, 0.12))),
        border: Border {
            color: Color::from_rgba(1.0, 1.0, 1.0, 0.25),
            width: 1.0,
            radius: Radius::from(5.0),
        },
        snap: true,
        ..container::Style::default()
    }
}

pub fn volume_track_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_WELL)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: Radius::from(999.0),
        },
        snap: true,
        ..container::Style::default()
    }
}

pub fn volume_fill_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(color)),
        border: Border {
            radius: Radius::from(999.0),
            ..Border::default()
        },
        snap: true,
        ..container::Style::default()
    }
}

// ---------------------------------------------------------------------------
// Button Styles
// ---------------------------------------------------------------------------

pub fn console_key_style(_theme: &Theme, status: button::Status) -> button::Style {
    let (bg, border_col, text_col) = match status {
        button::Status::Active => (BG_SURFACE, BORDER_KEY, TEXT_PRIMARY),
        button::Status::Hovered => (BG_SURFACE_HOVER, SAPPHIRE, Color::WHITE),
        button::Status::Pressed => (BG_SURFACE_PRESS, SAPPHIRE, SAPPHIRE),
        button::Status::Disabled => (BG_WELL, BORDER_SUBTLE, TEXT_MUTED),
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: text_col,
        border: Border {
            color: border_col,
            width: 1.0,
            radius: Radius::from(7.0),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub fn mute_button_style(muted: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        // Strictly obey `docs/mazda-ux-invariants.md` Section 5:
        // Mute uses Quiescent Neutral Slate — NEVER red!
        let (bg, border_col, text_col) = if muted {
            match status {
                button::Status::Active => (SLATE_QUIESCENT_BG, SLATE_QUIESCENT, TEXT_PRIMARY),
                button::Status::Hovered => (
                    Color::from_rgb(0.212, 0.259, 0.333),
                    TEXT_PRIMARY,
                    Color::WHITE,
                ),
                button::Status::Pressed => (BG_SURFACE_PRESS, SLATE_QUIESCENT, SLATE_QUIESCENT),
                button::Status::Disabled => (BG_WELL, BORDER_SUBTLE, TEXT_MUTED),
            }
        } else {
            match status {
                button::Status::Active => (BG_SURFACE, BORDER_KEY, TEXT_SECONDARY),
                button::Status::Hovered => (BG_SURFACE_HOVER, SAPPHIRE, Color::WHITE),
                button::Status::Pressed => (BG_SURFACE_PRESS, SAPPHIRE, SAPPHIRE),
                button::Status::Disabled => (BG_WELL, BORDER_SUBTLE, TEXT_MUTED),
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: text_col,
            border: Border {
                color: border_col,
                width: 1.0,
                radius: Radius::from(7.0),
            },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

pub fn cam_cycle_button_style(
    accent: Color,
    tinted: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let base_bg = if tinted {
            Color::from_rgba(
                BG_WELL.r + accent.r * 0.14,
                BG_WELL.g + accent.g * 0.14,
                BG_WELL.b + accent.b * 0.14,
                1.0,
            )
        } else {
            BG_WELL
        };
        let (bg, border_col) = match status {
            button::Status::Active => (base_bg, Color { a: 0.55, ..accent }),
            button::Status::Hovered => (BG_SURFACE_HOVER, accent),
            button::Status::Pressed => (BG_SURFACE_PRESS, accent),
            button::Status::Disabled => (BG_WELL, BORDER_SUBTLE),
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: TEXT_PRIMARY,
            border: Border {
                color: border_col,
                width: 1.0,
                radius: Radius::from(8.0),
            },
            shadow: Shadow::default(),
            snap: true,
        }
    }
}

pub fn ghost_chip_button_style(_theme: &Theme, status: button::Status) -> button::Style {
    let (bg, border_col, text_col) = match status {
        button::Status::Active => (BG_WELL, BORDER_KEY, TEXT_SECONDARY),
        button::Status::Hovered => (BG_SURFACE_HOVER, SAPPHIRE, Color::WHITE),
        button::Status::Pressed => (BG_SURFACE_PRESS, SAPPHIRE, SAPPHIRE),
        button::Status::Disabled => (BG_WELL, BORDER_SUBTLE, TEXT_MUTED),
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: text_col,
        border: Border {
            color: border_col,
            width: 1.0,
            radius: Radius::from(5.0),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub fn primary_action_style(_theme: &Theme, status: button::Status) -> button::Style {
    let (bg, border_col) = match status {
        button::Status::Active => (SAPPHIRE_DEEP, SAPPHIRE),
        button::Status::Hovered => (SAPPHIRE_HOVER, Color::from_rgb(0.678, 0.898, 1.0)),
        button::Status::Pressed => (SAPPHIRE_PRESS, SAPPHIRE),
        button::Status::Disabled => (BG_WELL, BORDER_SUBTLE),
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: Color::WHITE,
        border: Border {
            color: border_col,
            width: 1.0,
            radius: Radius::from(9.0),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.118, 0.329, 0.569, 0.35),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 8.0,
        },
        snap: true,
    }
}

// ---------------------------------------------------------------------------
// Native Toggler & Slider Styles
// ---------------------------------------------------------------------------

pub fn signal_toggler_style(
    on_bg: Color,
    on_border: Color,
    off_bg: Color,
    off_border: Color,
) -> impl Fn(&Theme, toggler::Status) -> toggler::Style {
    move |_theme: &Theme, status: toggler::Status| {
        let (is_on, hovered) = match status {
            toggler::Status::Active { is_toggled } => (is_toggled, false),
            toggler::Status::Hovered { is_toggled } => (is_toggled, true),
            toggler::Status::Disabled { is_toggled } => (is_toggled, false),
        };
        let bg = if is_on { on_bg } else { off_bg };
        let bcol = if hovered {
            TEXT_PRIMARY
        } else if is_on {
            on_border
        } else {
            off_border
        };
        let knob = if is_on { Color::WHITE } else { TEXT_SECONDARY };
        toggler::Style {
            background: Background::Color(bg),
            background_border_width: 1.0,
            background_border_color: bcol,
            foreground: Background::Color(knob),
            foreground_border_width: 0.0,
            foreground_border_color: Color::TRANSPARENT,
            text_color: Some(TEXT_PRIMARY),
            border_radius: None,
            padding_ratio: 0.14,
        }
    }
}

pub fn steering_slider_style(_theme: &Theme, status: slider::Status) -> slider::Style {
    let (handle_bg, handle_border, radius) = match status {
        slider::Status::Active => (SAPPHIRE, Color::WHITE, 7.5),
        slider::Status::Hovered => (Color::from_rgb(0.678, 0.902, 1.0), Color::WHITE, 8.5),
        slider::Status::Dragged => (Color::WHITE, SAPPHIRE, 8.5),
    };
    slider::Style {
        rail: slider::Rail {
            backgrounds: (
                Background::Color(Color::from_rgb(0.200, 0.420, 0.650)),
                Background::Color(Color::from_rgb(0.145, 0.184, 0.255)),
            ),
            width: 5.0,
            border: border::rounded(999.0),
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius },
            background: Background::Color(handle_bg),
            border_width: 1.5,
            border_color: handle_border,
        },
    }
}
