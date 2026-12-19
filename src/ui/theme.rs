use std::time::Duration;

use iced::widget::{Space, button, container, scrollable, text_input};
use iced::{Border, Color, Element, Padding, Shadow, Theme, Vector, gradient};

pub const NIGHT: Color = Color::from_rgb(0.044, 0.055, 0.122);
pub const TEXT_PRIMARY: Color = Color::from_rgb(0.94, 0.96, 1.0);
pub const TEXT_SECONDARY: Color = Color::from_rgb(0.73, 0.79, 0.91);
pub const TEXT_MUTED: Color = Color::from_rgb(0.60, 0.67, 0.81);
pub const DANGER: Color = Color::from_rgb(1.0, 0.59, 0.65);
pub const DANGER_SOFT: Color = Color::from_rgba(0.86, 0.22, 0.34, 0.21);
pub const SUCCESS: Color = Color::from_rgb(0.43, 0.88, 0.74);
pub const WARNING: Color = Color::from_rgb(0.98, 0.78, 0.45);

pub(super) const TAB_INDICATOR_DURATION: Duration = Duration::from_millis(220);
const TAB_INDICATOR_WIDTH: f32 = 32.0;
const TAB_INDICATOR_HEIGHT: f32 = 3.0;

pub(super) fn tab_indicator<'a, Message: 'a>(center: f32, top: f32) -> Element<'a, Message> {
    tab_indicator_sized(center, top, TAB_INDICATOR_WIDTH)
}

pub(super) fn tab_indicator_sized<'a, Message: 'a>(
    center: f32,
    top: f32,
    width: f32,
) -> Element<'a, Message> {
    let bar = container(Space::new(width, TAB_INDICATOR_HEIGHT))
        .style(|theme: &Theme| container::Style {
            background: Some(theme.palette().primary.into()),
            border: Border::default().rounded(TAB_INDICATOR_HEIGHT / 2.0),
            ..Default::default()
        });
    container(bar).padding(Padding {
        top,
        left: (center - width / 2.0).max(0.0),
        ..Padding::ZERO
    }).into()
}

pub fn glass_card_style(software_fallback: bool) -> impl Fn(&Theme) -> container::Style {
    move |theme| container::Style {
        background: Some(
            Color {
                a: if software_fallback { 0.97 } else { 0.76 },
                ..theme.palette().background
            }
            .into(),
        ),
        border: Border::default().rounded(20.0),
        shadow: Shadow {
            color: Color::from_rgba(0.01, 0.01, 0.05, 0.25),
            offset: Vector::new(0.0, 5.0),
            blur_radius: 17.0,
        },
        text_color: Some(TEXT_PRIMARY),
    }
}

pub fn glass_dock_style(software_fallback: bool) -> impl Fn(&Theme) -> container::Style {
    glass_card_style(software_fallback)
}

pub fn glass_tile_style(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(
            Color {
                a: 0.31,
                ..theme.palette().primary
            }
            .into(),
        ),
        border: Border::default().rounded(12.0),
        text_color: Some(TEXT_PRIMARY),
        ..Default::default()
    }
}

pub fn glass_modal_style(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(
            Color {
                a: 0.92,
                ..theme.palette().background
            }
            .into(),
        ),
        border: Border::default().rounded(26.0),
        text_color: Some(TEXT_PRIMARY),
        ..Default::default()
    }
}

pub fn status_pill_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Color { a: 0.12, ..color }.into()),
        border: Border::default().rounded(999.0),
        text_color: Some(TEXT_PRIMARY),
        ..Default::default()
    }
}

pub(super) fn button_opacity(mut style: button::Style, opacity: f32) -> button::Style {
    style.background = style.background.map(|background| background.scale_alpha(opacity));
    style.border.color.a *= opacity;
    style.shadow.color.a *= opacity;
    style.text_color.a *= opacity;
    style
}

pub fn outlined_button(theme: &Theme, status: button::Status) -> button::Style {
    outline(theme, status, theme.palette().primary, false)
}

pub(super) fn outlined_join_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = outlined_button(theme, status);
    let brightness = match status {
        button::Status::Active => 0.64,
        button::Status::Hovered => 0.82,
        button::Status::Pressed => 0.57,
        button::Status::Disabled => 0.48,
    };
    style.background = Some(join_background(theme, brightness).into());
    if status == button::Status::Active {
        style.border.color.a = 0.84;
    }
    style
}

pub(super) fn join_background(theme: &Theme, brightness: f32) -> Color {
    let glass = theme.palette().background;
    Color {
        a: 0.82,
        ..super::appearance::mix(Color::BLACK, glass, brightness)
    }
}

pub fn outlined_danger(theme: &Theme, status: button::Status) -> button::Style {
    outline(theme, status, DANGER, true)
}

fn outline(theme: &Theme, status: button::Status, tone: Color, always_border: bool) -> button::Style {
    let disabled = status == button::Status::Disabled;
    let active = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(Color { a: 0.42, ..theme.palette().background }.into()),
        text_color: if disabled { TEXT_MUTED } else { TEXT_PRIMARY },
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: Color {
                a: if disabled { 0.36 } else if active { 0.95 } else if always_border { 0.77 } else { 0.62 },
                ..tone
            },
        },
        ..Default::default()
    }
}

pub fn primary_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let palette = theme.palette();
    let accent = palette.primary;
    let hover_rim = super::appearance::mix(accent, Color::WHITE, 0.55);
    let (bg, text, border_color) = match status {
        button::Status::Active => (accent, NIGHT, Color { a: 0.0, ..hover_rim }),
        button::Status::Hovered => (accent, NIGHT, Color { a: 0.8, ..hover_rim }),
        button::Status::Pressed => (
            super::appearance::mix(accent, palette.background, 0.15),
            NIGHT,
            Color { a: 0.0, ..hover_rim },
        ),
        button::Status::Disabled => (
            Color {
                a: 0.62,
                ..super::appearance::mix(Color::BLACK, palette.background, 0.70)
            },
            TEXT_MUTED,
            Color { a: 0.46, ..accent },
        ),
    };
    button::Style {
        background: Some(bg.into()),
        text_color: text,
        border: Border {
            radius: 9.0.into(),
            width: 1.0,
            color: border_color,
        },
        ..Default::default()
    }
}

pub fn glass_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let palette = theme.palette();
    let tint = match status {
        button::Status::Hovered => 0.0,
        button::Status::Pressed => 0.22,
        _ => 0.0,
    };
    button::Style {
        background: Some(
            Color {
                a: 0.44,
                ..super::appearance::mix(palette.background, palette.primary, tint)
            }
            .into(),
        ),
        text_color: if status == button::Status::Disabled {
            TEXT_MUTED
        } else {
            TEXT_PRIMARY
        },
        border: Border {
            radius: 9.0.into(),
            width: 1.0,
            color: Color {
                a: match status {
                    button::Status::Hovered | button::Status::Pressed => 0.87,
                    button::Status::Disabled => 0.30,
                    button::Status::Active => 0.56,
                },
                ..palette.primary
            },
        },
        ..Default::default()
    }
}

pub fn room_button_style(
    glow: Color,
    hue: Color,
    flash: f32,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let (reflection, shadow) = match status {
            button::Status::Hovered => (0.22, 0.18),
            button::Status::Pressed => (0.28, 0.08),
            _ => (0.19, 0.16),
        };
        let top = Color {
            a: reflection + 0.15 * flash,
            ..glow
        };
        let bottom = Color { a: 0.45, ..hue };
        button::Style {
            background: Some(
                gradient::Linear::new(iced::Radians(2.62))
                    .add_stop(0.0, top)
                    .add_stop(1.0, bottom)
                    .into(),
            ),
            text_color: TEXT_PRIMARY,
            border: Border::default().rounded(20.0),
            shadow: Shadow {
                color: Color { a: shadow, ..NIGHT },
                offset: Vector::new(0.0, 5.0),
                blur_radius: 14.0,
            },
        }
    }
}

pub fn danger_button_style(_: &Theme, status: button::Status) -> button::Style {
    let opacity = match status {
        button::Status::Hovered => 0.32,
        button::Status::Pressed => 0.40,
        button::Status::Disabled => 0.09,
        _ => DANGER_SOFT.a,
    };
    button::Style {
        background: Some(
            Color {
                a: opacity,
                ..DANGER_SOFT
            }
            .into(),
        ),
        text_color: DANGER,
        border: Border::default().rounded(9.0),
        ..Default::default()
    }
}

pub fn link_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: None,
        text_color: if hovered {
            super::appearance::mix(theme.palette().primary, Color::WHITE, 0.20)
        } else {
            theme.palette().primary
        },
        border: Border {
            radius: 8.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn dock_item_style(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme, status| {
        if active {
            glass_button_style(theme, status)
        } else {
            transparent_button_style(theme, status)
        }
    }
}

pub fn glass_input_style(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let palette = theme.palette();
    let opacity = match status {
        text_input::Status::Active => 0.55,
        text_input::Status::Hovered => 0.73,
        text_input::Status::Focused => 0.84,
        text_input::Status::Disabled => 0.32,
    };
    text_input::Style {
        background: Color::TRANSPARENT.into(),
        border: Border {
            radius: 9.0.into(),
            width: 1.0,
            color: Color {
                a: opacity,
                ..palette.primary
            },
        },
        icon: TEXT_SECONDARY,
        placeholder: TEXT_MUTED,
        value: TEXT_PRIMARY,
        selection: Color {
            a: 0.46,
            ..palette.primary
        },
    }
}

pub fn switch_pill_style(on: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme, status| {
        let mut style = if on {
            primary_button_style(theme, status)
        } else {
            glass_button_style(theme, status)
        };
        style.border.radius = 999.0.into();
        style
    }
}

pub fn glass_scrollable_style(theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    let mut style = scrollable::default(theme, status);
    let opacity = match status {
        scrollable::Status::Hovered {
            is_vertical_scrollbar_hovered: true,
            ..
        }
        | scrollable::Status::Dragged {
            is_vertical_scrollbar_dragged: true,
            ..
        } => 0.52,
        _ => 0.24,
    };
    style.vertical_rail = scrollable::Rail {
        background: None,
        border: Border::default(),
        scroller: scrollable::Scroller {
            color: Color {
                a: opacity,
                ..theme.palette().primary
            },
            border: Border {
                radius: 999.0.into(),
                ..Default::default()
            },
        },
    };
    style.horizontal_rail = style.vertical_rail;
    style
}

pub(super) fn icon_button_style(theme: &Theme, status: button::Status) -> button::Style {
    button::Style {
        text_color: match status {
            button::Status::Hovered => theme.palette().primary,
            button::Status::Pressed => super::appearance::mix(theme.palette().primary, NIGHT, 0.21),
            _ => TEXT_PRIMARY,
        },
        ..Default::default()
    }
}

pub(super) fn transparent_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let opacity = match status {
        button::Status::Hovered => Some(0.12),
        button::Status::Pressed => Some(0.24),
        _ => None,
    };
    button::Style {
        background: opacity.map(|alpha| {
            Color {
                a: alpha,
                ..theme.palette().primary
            }
            .into()
        }),
        border: Border::default().rounded(9.0),
        text_color: TEXT_PRIMARY,
        ..Default::default()
    }
}

pub(super) fn skin_row_button_style(theme: &Theme, status: button::Status) -> button::Style {
    let opacity = match status {
        button::Status::Hovered => 0.40,
        button::Status::Pressed => 0.62,
        _ => 0.0,
    };
    button::Style {
        background: None,
        border: Border {
            color: Color {
                a: opacity,
                ..theme.palette().primary
            },
            width: 1.0,
            radius: 9.0.into(),
        },
        text_color: TEXT_PRIMARY,
        ..Default::default()
    }
}
