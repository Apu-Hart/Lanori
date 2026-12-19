use iced::widget::{Space, button, column, container, mouse_area, row, stack, text, text_input, toggler};
use iced::{Alignment, Border, Color, Element, Length, Padding, Theme, Vector, gradient};
use std::time::{Duration, Instant};

use crate::identity::{MAX_NICKNAME_CHARS, filter_nickname, valid_nickname};
use crate::renderer::glass_shader::{SettingsSurface, settings_glass_surface};

use super::appearance::{ThemePreset, mix};
use super::icons::{IconKind, IconMotion, icon_handle, moving_button_icon};
use super::theme::{DANGER, TAB_INDICATOR_DURATION, TEXT_PRIMARY, TEXT_SECONDARY, button_opacity, glass_input_style, outlined_button, primary_button_style, tab_indicator_sized};
use super::{Message, LanoriApp, dialog, motion};

pub(super) const NICKNAME_FIELD: &str = "nickname";
const EXIT_DURATION: Duration = Duration::from_millis(120);
const ENTER_DURATION: Duration = Duration::from_millis(180);
const CONTENT_TRAVEL: f32 = 8.0;
const CATEGORY_HEIGHT: f32 = 34.0;
const CATEGORY_WIDTH: f32 = 128.0;
const CATEGORY_GAP: f32 = 12.0;
const ROW_PANEL_HEIGHT: f32 = 62.0;
const NAME_CONTROL_HEIGHT: f32 = 36.0;
const NAME_FIELD_PADDING: f32 = 8.0;

#[derive(Clone, Copy)]
struct SectionLayer {
    notifications: bool,
    opacity: f32,
    offset: f32,
}

impl SectionLayer {
    fn resting(notifications: bool) -> Self {
        Self { notifications, opacity: 1.0, offset: 0.0 }
    }

    fn toward(self, opacity: f32, offset: f32, progress: f32) -> Self {
        Self {
            opacity: self.opacity + (opacity - self.opacity) * progress,
            offset: self.offset + (offset - self.offset) * progress,
            ..self
        }
    }
}

pub(super) struct SectionTransition {
    started: Instant,
    outline: f32,
    from: SectionLayer,
    target: bool,
}

impl SectionTransition {
    fn exit_duration(&self) -> Duration {
        if self.from.notifications == self.target || self.from.opacity <= 0.0 {
            Duration::ZERO
        } else {
            EXIT_DURATION
        }
    }

    fn outline(&self, now: Instant) -> f32 {
        let progress = motion::ease_out(motion::progress(self.started, now, TAB_INDICATOR_DURATION));
        self.outline + (f32::from(self.target) - self.outline) * progress
    }

    fn layer(&self, now: Instant) -> SectionLayer {
        let elapsed = now.saturating_duration_since(self.started);
        let exit = self.exit_duration();
        let direction = if self.target { -CONTENT_TRAVEL } else { CONTENT_TRAVEL };
        if elapsed < exit {
            let progress = motion::ease_out(motion::progress(self.started, now, exit));
            return self.from.toward(0.0, direction, progress);
        }

        let from = if self.from.notifications == self.target {
            self.from
        } else {
            SectionLayer { notifications: self.target, opacity: 0.0, offset: -direction }
        };
        let progress = motion::ease_out(motion::progress(self.started + exit, now, ENTER_DURATION));
        from.toward(1.0, 0.0, progress)
    }

    pub(super) fn finished(&self, now: Instant) -> bool {
        let duration = TAB_INDICATOR_DURATION.max(self.exit_duration() + ENTER_DURATION);
        now.saturating_duration_since(self.started) >= duration
    }
}

pub(super) fn nickname_error(name: &str) -> Option<&'static str> {
    (!name.is_empty() && !valid_nickname(name)).then_some(super::NICKNAME_ERROR)
}

impl LanoriApp {
    pub(super) fn relay_setting(&self, opacity: f32) -> Element<'_, Message> {
        let visual = self.visual();
        let accent = visual.accent;
        let room = self.room_snap.relay_target().is_some();
        let confirmed = !room || self.room_snap.relay_sync_state == "synced";
        let relay_on = if room { self.room_snap.relay_allow } else { self.config.relay_preference_enabled };
        let relay_switch = toggler(relay_on)
            .size(19)
            .style(move |theme, status| {
                let mut style = iced::widget::toggler::default(theme, status);
                let strength = if confirmed { 1.0 } else { 0.48 };
                style.background = if relay_on { accent.scale_alpha(0.65 * opacity * strength) }
                    else { visual.night.scale_alpha(0.7 * opacity) };
                style.foreground = TEXT_PRIMARY.scale_alpha(strength * opacity);
                style.background_border_width = 1.0;
                style.background_border_color = accent.scale_alpha(0.55 * opacity * strength);
                style
            })
            .on_toggle_maybe((!self.relay_busy && self.relay_saving.is_none() && !self.close_room_pending)
                .then_some(move |allow| Message::SetRelayPreference(confirmed && allow)));
        row![
            settings_icon(IconKind::Signal, 17.0, accent, opacity),
            text("联机互助").size(14),
            Space::with_width(Length::Fill),
            text(if confirmed { "" } else { "状态未确认" }).size(12),
            relay_switch,
        ].height(34).spacing(8).align_y(Alignment::Center).into()
    }

    fn settings_transition(&self) -> Option<&SectionTransition> {
        self.settings_changed.as_ref().filter(|_| self.motion_enabled())
    }

    pub(super) fn select_settings_section(&mut self, notifications: bool) {
        if self.notification_settings == notifications {
            return;
        }
        let started = Instant::now();
        let current = self.notification_settings;
        let (outline, from) = self.settings_transition().map_or_else(
            || (f32::from(current), SectionLayer::resting(current)),
            |transition| (transition.outline(started), transition.layer(started)),
        );
        self.dismiss_setting_menu();
        self.notification_settings = notifications;
        self.settings_changed = self.motion_enabled().then_some(SectionTransition {
            started,
            outline,
            from,
            target: notifications,
        });
    }

    pub(super) fn view_settings(&self, page_offset: Vector) -> Element<'_, Message> {
        let visual = self.visual();
        let now = Instant::now();
        let transition = self.settings_transition();
        let selection = transition.map_or(f32::from(self.notification_settings), |t| t.outline(now));
        let layer = transition.map_or_else(
            || SectionLayer::resting(self.notification_settings),
            |t| t.layer(now),
        );
        let available = self.window_width - 2.0 * (super::TITLE_SIDE_INSET + 26.0);
        let tab_width = ((available - CATEGORY_GAP) * 0.5).clamp(1.0, CATEGORY_WIDTH);
        let mut choices = row![].spacing(CATEGORY_GAP);
        for (notifications, label, icon) in [
            (false, "通用", IconKind::Settings),
            (true, "通知 / 更新", IconKind::Bell),
        ] {
            let emphasis = if notifications { selection } else { 1.0 - selection };
            let color = mix(TEXT_SECONDARY.scale_alpha(0.75), visual.accent, emphasis);
            choices = choices.push(
                button(
                    container(
                        row![
                            moving_button_icon(
                                icon,
                                16.0,
                                IconMotion { opacity: 0.80 + 0.20 * emphasis, ..Default::default() },
                            ),
                            text(label).size(14)
                        ]
                        .spacing(7)
                        .align_y(Alignment::Center),
                    )
                    .center(Length::Fill),
                )
                .width(tab_width)
                .height(CATEGORY_HEIGHT)
                .padding(0)
                .keyboard_label(label)
                .style(move |_, status| button::Style {
                    text_color: match status {
                        button::Status::Hovered => mix(color, TEXT_PRIMARY, 0.28),
                        button::Status::Pressed => mix(color, TEXT_PRIMARY, 0.16),
                        _ => color,
                    },
                    ..Default::default()
                })
                .on_press(Message::SettingsSection(notifications)),
            );
        }
        let indicator_center = tab_width * 0.5 + (tab_width + CATEGORY_GAP) * selection;
        let indicator_width = 32.0 + (54.0 - 32.0) * selection;
        let tabs = stack![
            choices,
            tab_indicator_sized(indicator_center, CATEGORY_HEIGHT - 1.0, indicator_width),
        ]
        .width(tab_width * 2.0 + CATEGORY_GAP)
        .height(CATEGORY_HEIGHT + 3.0);

        let opacity = layer.opacity;
        let offset = Vector::new(layer.offset, 0.0);
        let body = if layer.notifications {
            column![
                settings_panel(
                    visual.glass,
                    SettingsSurface::First,
                    ROW_PANEL_HEIGHT,
                    opacity,
                    self.release_setting(false, page_offset + offset, opacity)
                ),
                settings_panel(
                    visual.glass,
                    SettingsSurface::Second,
                    ROW_PANEL_HEIGHT,
                    opacity,
                    self.release_setting(true, page_offset + offset, opacity)
                ),
            ]
            .spacing(12)
            .into()
        } else {
            self.general_settings(opacity)
        };
        let body = dialog::inert(
            dialog::slide_by(body, offset),
            layer.opacity < 1.0 || layer.offset != 0.0 || layer.notifications != self.notification_settings,
        );
        let content = column![tabs, body]
            .spacing(18)
            .width(Length::Fill)
            .max_width(700)
            .align_x(Alignment::Center);
        container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .padding([20, 26])
            .into()
    }

    fn nickname_available(&self) -> bool {
        !self.room_start_pending
            && match self.room_snap.state_name.as_str() {
                "host-scanning" | "host-starting" | "guest-connecting" | "guest-starting" => false,
                _ => true,
            }
    }

    pub(super) fn nickname_can_save(&self) -> bool {
        self.nickname_available()
            && !self.nickname_saving
            && self.nickname_input != self.config.nickname
            && valid_nickname(&self.nickname_input)
    }

    fn nickname_field(&self, placeholder: &'static str, opacity: f32) -> text_input::TextInput<'_, Message> {
        text_input(placeholder, &self.nickname_input)
            .id(text_input::Id::new(NICKNAME_FIELD))
            .size(14)
            .padding([7, 10])
            .filter_insert(|text, retained| {
                filter_nickname(text, MAX_NICKNAME_CHARS.saturating_sub(retained))
            })
            .on_input_maybe(
                (!self.nickname_saving && self.nickname_available())
                    .then_some(Message::NicknameChanged),
            )
            .animate_focus(self.motion_enabled())
            .style(move |theme, status| {
                let mut style = glass_input_style(theme, status);
                style.background = style.background.scale_alpha(opacity);
                style.border.color = style.border.color.scale_alpha(opacity);
                style.icon = style.icon.scale_alpha(opacity);
                style.placeholder = style.placeholder.scale_alpha(opacity);
                style.value = style.value.scale_alpha(opacity);
                style.selection = style.selection.scale_alpha(opacity);
                style
            })
    }

    pub(super) fn view_nickname_prompt(&self, now: Instant) -> (Element<'_, Message>, Element<'_, Message>) {
        let raw_error = nickname_error(&self.nickname_input);
        let can_submit = !self.nickname_saving && valid_nickname(&self.nickname_input);
        let shown_error = self.nickname_touched.then_some(raw_error).flatten();
        let (error_height, error_alpha, error_label) =
            self.nickname_error_motion.sample(now, shown_error, self.motion_enabled());

        let heading = text("给自己取个好听的名字叭꒰ঌ ⌯' ꇴ '⌯ ໒")
            .shaping(text::Shaping::Advanced)
            .size(18)
            .align_x(Alignment::Center);

        let mut field_group = column![
            self.nickname_field("支持 2–6 个汉字、英文字母或数字", 1.0)
                .width(Length::Fill)
                .validation_color(shown_error.map(|_| DANGER))
                .on_submit_maybe(can_submit.then_some(Message::SaveNickname)),
        ]
        .width(268)
        .align_x(Alignment::Start);
        if error_height > 0.1 {
            let label = error_label.unwrap_or("");
            let error_row = container(
                container(
                    text(label)
                        .size(12)
                        .color(Color { a: error_alpha, ..DANGER }),
                )
                .padding(Padding { top: 6.0, right: 0.0, bottom: 0.0, left: 0.0 }),
            )
            .height(Length::Fixed(error_height))
            .clip(true);
            field_group = field_group.push(error_row);
        }

        let body = column![heading, field_group]
            .spacing(12)
            .align_x(Alignment::Center);
        let confirm = button("确定")
            .padding([7, 22])
            .style(primary_button_style)
            .animate_border(self.motion_enabled())
            .on_press_maybe(can_submit.then_some(Message::SaveNickname));
        (body.into(), confirm.into())
    }

    pub(super) fn view_first_theme(&self) -> Element<'_, Message> {
        let mut previews = row![].width(Length::Fill).spacing(9);
        for (preset, label) in [
            (ThemePreset::Midnight, "深海"),
            (ThemePreset::Mulberry, "暮莓"),
            (ThemePreset::Moss, "松影"),
        ] {
            previews = previews.push(theme_card(label, preset, false, 86.0, self.motion_enabled(), 1.0, true));
        }
        column![text("选择一个你喜欢的主题色吧").size(19).align_x(Alignment::Center),
            previews]
            .spacing(15).align_x(Alignment::Center).into()
    }

    fn general_settings(&self, opacity: f32) -> Element<'_, Message> {
        let motion = self.motion_enabled();
        let active = self.config.appearance.theme;
        let visual = self.visual();
        let accent = visual.accent;
        let field_width = (self.window_width * 0.20).clamp(120.0, 205.0);
        let (save_label, save_width) = if self.nickname_saving {
            ("保存中", 70)
        } else if !self.nickname_available() {
            ("暂不可修改", 96)
        } else {
            ("保存", 70)
        };
        let field = self
            .nickname_field("", opacity)
            .width(field_width)
            .validation_color(
                (self.nickname_input != self.config.nickname && !valid_nickname(&self.nickname_input))
                    .then_some(DANGER),
            )
            .on_submit_maybe(self.nickname_can_save().then_some(Message::SaveNickname))
            .line_height(iced::Pixels(NAME_CONTROL_HEIGHT - 2.0 * NAME_FIELD_PADDING))
            .padding([NAME_FIELD_PADDING, 10.0]);
        let button_style = move |theme: &Theme, status| {
            button_opacity(outlined_button(theme, status), opacity)
        };
        let save = button(container(text(save_label).size(14)).center(Length::Fill))
            .width(save_width)
            .height(NAME_CONTROL_HEIGHT)
            .padding(0)
            .style(button_style)
            .animate_border(motion)
            .on_press_maybe(self.nickname_can_save().then_some(Message::SaveNickname));
        let name = row![
            row![
                settings_icon(IconKind::Group, 17.0, accent, opacity),
                text("玩家名字").size(14),
            ]
            .spacing(7)
            .align_y(Alignment::Center),
            Space::with_width(Length::Fill),
            field,
            save
        ]
        .spacing(9)
        .align_y(Alignment::Center);

        let relay = self.relay_setting(opacity);

        let preview_height = (self.window_height * 0.17).clamp(78.0, 130.0);
        let previews = [
            (ThemePreset::Midnight, "深海"),
            (ThemePreset::Mulberry, "暮莓"),
            (ThemePreset::Moss, "松影"),
        ]
        .into_iter()
        .fold(
            row![].width(Length::Fill).spacing(9),
            |previews, (preset, label)| {
                previews.push(theme_card(
                    label,
                    preset,
                    preset == active,
                    preview_height,
                    motion,
                    opacity,
                    false,
                ))
            },
        );
        let theme = column![
            row![
                settings_icon(IconKind::Palette, 17.0, accent, opacity),
                text("主题").size(14),
            ]
            .spacing(7)
            .align_y(Alignment::Center),
            previews,
        ]
        .spacing(10);
        let mut settings = column![
            settings_panel(
                visual.glass,
                SettingsSurface::First,
                ROW_PANEL_HEIGHT + 38.0,
                opacity,
                column![name, relay].spacing(8).into()
            ),
            settings_panel(
                visual.glass,
                SettingsSurface::Second,
                preview_height + 57.0,
                opacity,
                theme.into()
            ),
        ]
        .width(Length::Fill)
        .spacing(12);
        if self.identity_error.is_some() {
            settings = settings.push(
                row![
                    text("本机身份文件异常").size(13).color(DANGER.scale_alpha(opacity)),
                    Space::with_width(Length::Fill),
                    button(text("重建身份").size(14))
                        .padding([6, 9])
                        .style(button_style)
                        .on_press(Message::RebuildCorruptIdentity),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }
        settings.into()
    }
}

pub(super) fn settings_icon(
    kind: IconKind,
    size: f32,
    color: Color,
    opacity: f32,
) -> Element<'static, Message> {
    iced::widget::image(icon_handle(kind, color))
        .width(size)
        .height(size)
        .content_fit(iced::ContentFit::Contain)
        .opacity(opacity)
        .into()
}

fn settings_panel<'a>(
    tint: Color,
    surface: SettingsSurface,
    height: f32,
    opacity: f32,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    stack![
        settings_glass_surface(tint, surface, Length::Fill, opacity),
        container(content)
            .width(Length::Fill)
            .center_y(Length::Fill)
            .padding([10, 16])
            .style(move |_| container::Style::default().color(TEXT_PRIMARY.scale_alpha(opacity))),
    ]
    .width(Length::Fill)
    .height(height)
    .into()
}

fn theme_card(
    label: &'static str,
    preset: ThemePreset,
    selected: bool,
    height: f32,
    motion: bool,
    opacity: f32,
    preview_on_hover: bool,
) -> Element<'static, Message> {
    let visual = preset.visual();
    let label = container(text(label).size(14).color(TEXT_PRIMARY.scale_alpha(opacity)))
        .padding([4, 9])
        .style(move |_| container::Style {
            background: Some(
                Color {
                    a: 0.77 * opacity,
                    ..visual.night
                }
                .into(),
            ),
            border: Border::default().rounded(8.0),
            ..Default::default()
        });
    let mut footer = row![label, Space::with_width(Length::Fill)].align_y(Alignment::Center);
    if selected {
        footer = footer.push(
            container(settings_icon(IconKind::Check, 13.0, TEXT_PRIMARY, opacity))
                .center(22)
                .style(move |theme| {
                    let mut style = super::theme::status_pill_style(visual.accent)(theme);
                    style.background = style.background.map(|color| color.scale_alpha(opacity));
                    style
                }),
        );
    }
    let content = container(footer)
        .align_y(Alignment::End)
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(8);
    let preview = gradient::Linear::new(2.32)
        .add_stop(0.0, visual.night)
        .add_stop(0.30, visual.sky)
        .add_stop(0.48, mix(visual.glow, visual.ribbon, 0.68))
        .add_stop(0.66, visual.haze)
        .add_stop(1.0, visual.night);
    let lift = |color: Color| mix(color, Color::WHITE, 0.06);
    let hovered_preview = gradient::Linear::new(2.32)
        .add_stop(0.0, lift(visual.night))
        .add_stop(0.30, lift(visual.sky))
        .add_stop(0.48, lift(mix(visual.glow, visual.ribbon, 0.68)))
        .add_stop(0.66, lift(visual.haze))
        .add_stop(1.0, lift(visual.night));

    let card = button(content)
        .padding(0)
        .height(height)
        .width(Length::Fill)
        .animate_border(motion)
        .style(move |_, status| {
            let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
            button_opacity(button::Style {
                background: Some(if hovered && !selected { hovered_preview } else { preview }.into()),
                border: Border {
                    radius: 13.0.into(),
                    width: if selected { 1.5 } else { 1.0 },
                    color: if selected {
                        Color { a: 0.94, ..visual.accent }
                    } else if hovered {
                        Color { a: 0.92, ..visual.accent }
                    } else {
                        // Subtle unified non-zero border avoids jagged transparent corners in the gradient quad SDF
                        Color { a: 0.14, ..TEXT_PRIMARY }
                    },
                },
                ..Default::default()
            }, opacity)
        })
        .on_press(Message::SelectTheme(preset));
    if preview_on_hover {
        container(
            mouse_area(card)
                .on_enter(Message::PreviewThemeEnter(preset))
                .on_exit(Message::PreviewThemeExit(preset)),
        )
        .width(Length::FillPortion(1))
        .into()
    } else {
        container(card).width(Length::FillPortion(1)).into()
    }
}
