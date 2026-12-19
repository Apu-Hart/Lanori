use crate::renderer::glass_shader::FocusRegions;
use iced::widget::{Space, button, container, image, mouse_area, row, stack, text};
use iced::{Alignment, Element, Length};

use crate::platform::window_frame::{
    CONTROL_DOCK_HEIGHT, CONTROL_DOCK_WIDTH, TITLE_SIDE_INSET, TITLE_TOP_INSET, WINDOW_CONTROL_GAP,
    WINDOW_CONTROL_INSET, WINDOW_CONTROL_SIZE,
};

use super::Message;
use super::icons::{IconKind, IconMotion, icon_handle, moving_icon};
use super::theme::TEXT_PRIMARY;

pub fn title_bar(
    intro: Option<f32>,
    focus: Option<&FocusRegions>,
    visual: super::appearance::Visual,
    log_position: f32,
    maximized: bool,
    logo_distance: f32,
) -> Element<'static, Message> {
    let title = intro.map_or(1.0, |p| super::motion::smoothstep((p - 0.54) / 0.43));
    let label = container(
        row![
            if intro.is_some() {
                Element::from(Space::new(32.0, 32.0))
            } else {
                button(super::logo::view(logo_distance, visual.accent))
                    .padding(0)
                    .style(|_, _| button::Style::default())
                    .on_press(Message::AnimateLogo)
                    .into()
            },
            text("Lanori").size(19).color(iced::Color {
                a: title,
                ..TEXT_PRIMARY
            }),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .clip(true)
    .padding([2, 8]);
    let brand = mouse_area(label).on_press(Message::DragWindow).on_right_press(Message::OpenWindowMenu);
    let entry = intro.map_or(1.0, super::dock::focus_entry);
    let control = |kind, angle, message| {
        let icon = moving_icon(
            kind,
            15.0,
            TEXT_PRIMARY,
            IconMotion {
                angle,
                opacity: entry,
                ..Default::default()
            },
        );
        button(container(icon).center(WINDOW_CONTROL_SIZE))
            .padding(0)
            .style(|_, _| button::Style::default())
            .on_press(message)
    };
    let glass = crate::renderer::glass_shader::title_glass_surface(
        CONTROL_DOCK_WIDTH,
        CONTROL_DOCK_HEIGHT,
        visual.glass,
        entry,
    );
    let controls = row![
        control(
            IconKind::ChevronDown,
            log_position * std::f32::consts::PI,
            Message::ToggleLogMenu
        ),
        control(IconKind::Minimize, 0.0, Message::MinimizeWindow),
        control(
            if maximized {
                IconKind::Restore
            } else {
                IconKind::Maximize
            },
            0.0,
            Message::ToggleMaximize
        ),
        control(IconKind::Close, 0.0, Message::CloseWindow),
    ]
    .spacing(WINDOW_CONTROL_GAP);
    let dock = stack![
        container(glass).center(Length::Fill),
        container(controls).padding(WINDOW_CONTROL_INSET),
    ]
    .width(CONTROL_DOCK_WIDTH)
    .height(CONTROL_DOCK_HEIGHT);
    let blur = if entry > 0.0 {
        2.7 * (1.0 - entry)
    } else {
        0.0
    };
    let dock = super::dialog::optical_focus(dock.into(), focus, 1.0, 1.0, blur);
    row![brand, dock].align_y(Alignment::Center).into()
}

pub fn intro(
    progress: f32,
    width: f32,
    height: f32,
    focus: Option<&FocusRegions>,
    accent: iced::Color,
) -> Element<'static, Message> {
    let sharpness = super::motion::smoothstep(progress / 0.42);
    let travel = super::motion::smoothstep((progress - 0.42) / 0.58);
    let centered_size = 78.0 * (0.97 + 0.03 * sharpness);
    let size = centered_size + (32.0 - centered_size) * travel;
    let x = (width - size) * 0.5 * (1.0 - travel) + (TITLE_SIDE_INSET + 8.0) * travel;
    let y = (height - size) * 0.5 * (1.0 - travel)
        + (TITLE_TOP_INSET + (CONTROL_DOCK_HEIGHT - 32.0) * 0.5) * travel;
    let opacity = 0.18 + 0.82 * super::motion::smoothstep(progress / 0.38);
    let logo = image(icon_handle(IconKind::Logo, accent))
        .width(size)
        .height(size)
        .opacity(opacity);
    let logo = super::dialog::optical_focus(logo.into(), focus, 1.0, 1.0, 3.8 * (1.0 - sharpness));
    container(logo)
        .padding(iced::Padding {
            top: y.max(0.0),
            left: x.max(0.0),
            ..iced::Padding::ZERO
        })
        .into()
}
