//! Colours, fonts and widget styles.

use iced::font::Weight;
use iced::theme::Palette;
use iced::widget::{button, checkbox, container, progress_bar, scrollable, text, text_input};
use iced::{Border, Color, Font, Shadow, Theme, Vector, color};

/// Covers Latin and Thai, so names look the same on every system.
pub const FONT: Font = Font::with_name("IBM Plex Sans Thai");
pub const MEDIUM: Font = Font {
    weight: Weight::Medium,
    ..FONT
};
pub const BOLD: Font = Font {
    weight: Weight::Semibold,
    ..FONT
};

const RADIUS: f32 = 8.0;

pub fn theme(dark: bool) -> Theme {
    if dark {
        Theme::custom(
            "Dark",
            Palette {
                background: color!(0x14171c),
                text: color!(0xe6e9ee),
                primary: color!(0x6b9bff),
                success: color!(0x5cc294),
                warning: color!(0xe3b15c),
                danger: color!(0xef7a72),
            },
        )
    } else {
        Theme::custom(
            "Light",
            Palette {
                background: color!(0xffffff),
                text: color!(0x171c26),
                primary: color!(0x2457d6),
                success: color!(0x1a7f55),
                warning: color!(0x946010),
                danger: color!(0xc2362d),
            },
        )
    }
}

// Colours derived from the palette

/// The text colour, thinned out: used for borders, hovers and quiet surfaces.
pub fn ink(theme: &Theme, alpha: f32) -> Color {
    theme.palette().text.scale_alpha(alpha)
}

pub fn accent(theme: &Theme) -> Color {
    theme.palette().primary
}

/// Like [`ink`] but opaque: icons ignore the alpha of their colour.
pub fn tone(theme: &Theme, amount: f32) -> Color {
    let (text, back) = (theme.palette().text, theme.palette().background);
    let mix = |t: f32, b: f32| t * amount + b * (1.0 - amount);
    Color::from_rgb(
        mix(text.r, back.r),
        mix(text.g, back.g),
        mix(text.b, back.b),
    )
}

pub fn subtle(theme: &Theme) -> Color {
    tone(theme, 0.66)
}

fn is_dark(theme: &Theme) -> bool {
    theme.extended_palette().is_dark
}

fn raised(theme: &Theme) -> Color {
    if is_dark(theme) {
        color!(0x1d2127)
    } else {
        Color::WHITE
    }
}

fn border(color: Color) -> Border {
    Border {
        color,
        width: 1.0,
        radius: RADIUS.into(),
    }
}

pub fn muted(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(subtle(theme)),
    }
}

// Containers

pub fn sidebar(theme: &Theme) -> container::Style {
    container::Style::default().background(if is_dark(theme) {
        color!(0x0f1216)
    } else {
        color!(0xf4f6f9)
    })
}

/// A quiet box inside another surface.
pub fn inset(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(ink(theme, 0.045).into()),
        border: Border {
            radius: RADIUS.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The CDN address box.
pub fn highlight(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(accent(theme).scale_alpha(0.09).into()),
        border: Border {
            radius: RADIUS.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn outlined(theme: &Theme) -> container::Style {
    container::Style {
        border: border(ink(theme, 0.12)),
        ..Default::default()
    }
}

pub fn dialog(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(raised(theme).into()),
        border: Border {
            color: ink(theme, 0.1),
            width: 1.0,
            radius: 14.0.into(),
        },
        shadow: Shadow {
            color: Color::BLACK.scale_alpha(0.25),
            offset: Vector::new(0.0, 12.0),
            blur_radius: 40.0,
        },
        ..Default::default()
    }
}

pub fn tooltip(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(raised(theme).into()),
        border: border(ink(theme, 0.14)),
        shadow: Shadow {
            color: Color::BLACK.scale_alpha(0.18),
            offset: Vector::new(0.0, 4.0),
            blur_radius: 14.0,
        },
        ..Default::default()
    }
}

/// Inverted, so that it stands out over any content.
pub fn toast(error: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme| {
        let (background, text) = if error {
            (color!(0xa82c24), Color::WHITE)
        } else if is_dark(theme) {
            (color!(0xe6e9ee), color!(0x171c26))
        } else {
            (color!(0x1f2530), Color::WHITE)
        };
        container::Style {
            text_color: Some(text),
            background: Some(background.into()),
            border: Border {
                radius: 10.0.into(),
                ..Default::default()
            },
            shadow: Shadow {
                color: Color::BLACK.scale_alpha(0.25),
                offset: Vector::new(0.0, 6.0),
                blur_radius: 20.0,
            },
            ..Default::default()
        }
    }
}

pub fn scrim(_: &Theme) -> container::Style {
    container::Style::default().background(Color::BLACK.scale_alpha(0.45))
}

// Buttons

fn filled(background: Color, text: Color, status: button::Status) -> button::Style {
    let alpha = match status {
        button::Status::Active => 1.0,
        button::Status::Hovered | button::Status::Pressed => 0.87,
        button::Status::Disabled => 0.4,
    };
    button::Style {
        background: Some(background.scale_alpha(alpha).into()),
        text_color: text,
        border: Border {
            radius: RADIUS.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Text on a primary or danger button.
pub fn on_fill(theme: &Theme) -> Color {
    if is_dark(theme) {
        color!(0x10141b)
    } else {
        Color::WHITE
    }
}

pub fn primary(theme: &Theme, status: button::Status) -> button::Style {
    filled(accent(theme), on_fill(theme), status)
}

pub fn danger(theme: &Theme, status: button::Status) -> button::Style {
    filled(theme.palette().danger, on_fill(theme), status)
}

pub fn quiet(theme: &Theme, status: button::Status) -> button::Style {
    let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
    let fade = if status == button::Status::Disabled {
        0.45
    } else {
        1.0
    };
    button::Style {
        background: hover.then(|| ink(theme, 0.06).into()),
        text_color: ink(theme, fade),
        border: border(ink(theme, 0.16)),
        ..Default::default()
    }
}

/// A [`quiet`] button that is switched on.
pub fn toggled(theme: &Theme, status: button::Status) -> button::Style {
    let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(
            accent(theme)
                .scale_alpha(if hover { 0.2 } else { 0.13 })
                .into(),
        ),
        text_color: accent(theme),
        border: border(accent(theme)),
        ..Default::default()
    }
}

/// No outline until hovered.
pub fn ghost(theme: &Theme, status: button::Status) -> button::Style {
    let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: hover.then(|| ink(theme, 0.08).into()),
        text_color: theme.palette().text,
        border: Border {
            radius: RADIUS.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// List entries: buckets and objects.
pub fn item(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme, status| {
        let mut style = ghost(theme, status);
        if active {
            style.background = Some(accent(theme).scale_alpha(0.13).into());
        } else if style.background.is_some() {
            style.background = Some(ink(theme, 0.045).into());
        }
        style
    }
}

// Other widgets

pub fn input(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let focused = matches!(status, text_input::Status::Focused { .. });
    text_input::Style {
        background: if is_dark(theme) {
            ink(theme, 0.05).into()
        } else {
            Color::WHITE.into()
        },
        border: border(if focused {
            accent(theme)
        } else {
            ink(theme, 0.18)
        }),
        icon: subtle(theme),
        placeholder: ink(theme, 0.5),
        value: if status == text_input::Status::Disabled {
            subtle(theme)
        } else {
            theme.palette().text
        },
        selection: accent(theme).scale_alpha(0.3),
    }
}

pub fn check(theme: &Theme, status: checkbox::Status) -> checkbox::Style {
    let (checked, hovered) = match status {
        checkbox::Status::Active { is_checked } => (is_checked, false),
        checkbox::Status::Hovered { is_checked } => (is_checked, true),
        checkbox::Status::Disabled { is_checked } => (is_checked, false),
    };
    checkbox::Style {
        background: if checked {
            accent(theme).into()
        } else {
            Color::TRANSPARENT.into()
        },
        icon_color: on_fill(theme),
        border: Border {
            color: if checked {
                accent(theme)
            } else {
                ink(theme, if hovered { 0.6 } else { 0.32 })
            },
            width: 1.0,
            radius: 4.0.into(),
        },
        text_color: None,
    }
}

pub fn progress(theme: &Theme) -> progress_bar::Style {
    progress_bar::Style {
        background: ink(theme, 0.1).into(),
        bar: accent(theme).into(),
        border: Border {
            radius: 4.0.into(),
            ..Default::default()
        },
    }
}

/// Only the handle shows, no rail.
pub fn scroll(theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    let mut style = scrollable::default(theme, status);
    let active = !matches!(status, scrollable::Status::Active { .. });
    for rail in [&mut style.vertical_rail, &mut style.horizontal_rail] {
        rail.background = None;
        rail.scroller.background = ink(theme, if active { 0.35 } else { 0.18 }).into();
        rail.scroller.border.radius = 4.0.into();
    }
    style
}
