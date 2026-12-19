use std::time::Instant;

use iced::widget::{Space, button, column, container, mouse_area, row, stack, text};
use iced::{Alignment, Color, Element, Length, Padding};

use crate::platform::window_frame::{CONTROL_DOCK_HEIGHT, LOG_ARROW_CENTER_RIGHT, TITLE_TOP_INSET};
use crate::renderer::glass_shader::glass_capsule;

use super::Message;
use super::appearance::{Visual, mix};
use super::icons::{IconKind, button_icon};
use super::theme::{TEXT_PRIMARY, icon_button_style};

#[derive(Default)]
pub(super) struct LogMenu(super::motion::Spring, Option<f32>);

impl LogMenu {
    pub fn visible(&self) -> bool {
        self.0.open || self.0.position > 0.0
    }

    pub fn moving(&self) -> bool {
        self.0.frame.is_some()
    }

    pub fn set_open(&mut self, open: bool, animate: bool) {
        self.0.set(open, animate);
    }

    pub fn toggle(&mut self, animate: bool) {
        let open = !self.0.open || self.1.is_some();
        self.1 = None;
        self.set_open(open, animate);
    }

    pub fn open_window(&mut self, x: f32, animate: bool) {
        self.1 = Some(x);
        self.set_open(true, animate);
    }

    pub fn advance(&mut self, now: Instant) {
        self.0.advance(now);
    }

    pub fn position(&self) -> f32 {
        self.0.position.clamp(0.0, 1.0)
    }

    pub fn view(&self, visual: Visual, window_width: f32) -> Element<'static, Message> {
        let progress = self.position();
        if progress <= 0.0 {
            return Space::new(0, 0).into();
        }
        let closing = self.1.is_some();
        let export = cfg!(windows) && !closing;
        let (width, height) = super::motion::menu_capsule(progress, 146.0, if export { 83.0 } else { 44.0 });
        let drop_top = TITLE_TOP_INSET + CONTROL_DOCK_HEIGHT + 3.0 * progress;
        let tint = mix(visual.glass, visual.sky, 0.16 * progress);
        let surface = glass_capsule(width, height, (height * 0.5).min(16.0), tint, 0.86, 1);
        let mut material = stack![surface].width(width).height(height);
        if progress > 0.75 {
            let strength = ((progress - 0.75) / 0.25).clamp(0.0, 1.0);
            let label_text = if closing { "关闭软件" } else { "日志目录" };
            let label = text(label_text).size(14).wrapping(text::Wrapping::None);
            let icon = button_icon(if closing { IconKind::Close } else { IconKind::Folder }, 17.0);
            let entry = button(row![icon, label].spacing(7).align_y(Alignment::Center))
                .width(Length::Fill)
                .padding([8, 10])
                .style(move |theme, status| {
                    let mut style = if closing {
                        super::theme::outlined_danger(theme, status)
                    } else {
                        icon_button_style(theme, status)
                    };
                    if closing { style.text_color = super::theme::DANGER; }
                    style.text_color.a *= strength;
                    style
                })
                .on_press_maybe(
                    (self.0.open && progress >= 0.87).then_some(if closing { Message::CloseWindow } else { Message::OpenLogsFolder }),
                );
            let mut entry_layers = stack![entry].width(Length::Fill);
            if strength < 0.92 {
                let spread = (1.0 - strength) * 2.5;
                let veil = Color {
                    a: strength * (1.0 - strength) * 0.46,
                    ..TEXT_PRIMARY
                };
                for shift in [-spread, spread] {
                    entry_layers = entry_layers.push(
                        container(super::dialog::slide(
                            text(label_text)
                                .size(14)
                                .wrapping(text::Wrapping::None)
                                .color(veil)
                                .into(),
                            shift,
                        ))
                        .padding(Padding {
                            top: 8.0,
                            left: 34.0,
                            ..Padding::ZERO
                        }),
                    );
                }
            }
            let mut entries = column![entry_layers].spacing(3);
            if export {
                entries = entries.push(button(row![
                    button_icon(IconKind::Folder, 17.0),
                    text("导出日志").size(14).wrapping(text::Wrapping::None),
                ].spacing(7).align_y(Alignment::Center))
                    .width(Length::Fill).padding([8, 10])
                    .style(move |theme, status| {
                        let mut style = icon_button_style(theme, status);
                        style.text_color.a *= strength;
                        style
                    })
                    .on_press_maybe((self.0.open && progress >= 0.87).then_some(Message::ExportLogs)));
            }
            material = material.push(
                container(entries)
                    .width(Length::Fill)
                    .clip(true)
                    .padding(Padding {
                        top: ((height - if export { 71.0 } else { 34.0 }) * 0.5).max(0.0),
                        left: 8.0,
                        right: 8.0,
                        ..Padding::ZERO
                    }),
            );
        }
        let panel = container(material)
            .width(Length::Fill)
            .align_x(Alignment::End)
            .padding(Padding {
                right: if let Some(x) = self.1 {
                    (window_width - x - width).clamp(5.0, (window_width - width - 5.0).max(5.0))
                } else {
                    (LOG_ARROW_CENTER_RIGHT - width * 0.5).max(5.0)
                },
                top: drop_top,
                ..Padding::ZERO
            });
        let outside = mouse_area(Space::new(Length::Fill, Length::Fill));
        let outside = if self.visible() {
            outside.on_press(Message::CloseLogMenu)
        } else {
            outside
        };
        stack![
            container(outside).padding(Padding {
                top: 49.0,
                ..Padding::ZERO
            }),
            panel,
        ]
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn reversing_a_morph_keeps_its_current_geometry() {
        let mut menu = LogMenu::default();
        menu.set_open(true, true);
        let start = menu.0.frame.unwrap();
        for frame in 1..=6 {
            menu.advance(start + Duration::from_millis(frame * 16));
        }
        let expanded_part = menu.0.position;
        assert!((0.1..0.9).contains(&expanded_part));
        menu.set_open(false, true);
        assert_eq!(menu.0.position, expanded_part);
        let start = menu.0.frame.unwrap();
        for frame in 1..=60 {
            menu.advance(start + Duration::from_millis(frame * 16));
        }
        assert_eq!(menu.0.position, 0.0);
        assert!(!menu.visible());
        assert!(!menu.moving());
    }
}
