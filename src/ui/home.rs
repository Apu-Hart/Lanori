use crate::renderer::glass_shader::FocusRegions;
use crate::controller::CloseRoomError;
use crate::ui::icons::{IconKind, IconMotion, moving_icon};
use crate::ui::theme::{
    TEXT_PRIMARY, TEXT_SECONDARY, outlined_button, room_button_style,
};
use crate::ui::{Message, LanoriApp};
use iced::widget::{Space, button, column, container, row, stack, text};
use iced::{Alignment, Border, Color, Element, Length, Vector};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlayStage {
    Lobby,
    Room(bool),
    Waiting(&'static str),
    Closing { title: &'static str, detail: &'static str, failed: bool },
    Notice,
}

#[derive(Clone, Copy)]
pub(super) struct PlayLayer {
    stage: PlayStage,
    opacity: f32,
    offset: f32,
}

pub(super) struct PlayTransition {
    start: Instant,
    target: PlayStage,
    from: PlayLayer,
    exit: Duration,
}

impl PlayTransition {
    const EXIT: Duration = Duration::from_millis(140);
    const ENTER: Duration = Duration::from_millis(160);

    fn new(start: Instant, from: PlayLayer, target: PlayStage) -> Self {
        let exit = if from.stage == target || from.opacity <= 0.0 {
            Duration::ZERO
        } else {
            Self::EXIT
        };
        Self { start, target, from, exit }
    }

    pub(super) fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= self.exit + Self::ENTER
    }

    fn layer(&self, now: Instant) -> PlayLayer {
        if now.saturating_duration_since(self.start) < self.exit {
            let t = super::motion::ease_out(super::motion::progress(self.start, now, self.exit));
            return PlayLayer {
                stage: self.from.stage,
                opacity: self.from.opacity * (1.0 - t),
                offset: self.from.offset + (-6.0 - self.from.offset) * t,
            };
        }

        let from = if self.from.stage == self.target {
            self.from
        } else {
            PlayLayer { stage: self.target, opacity: 0.0, offset: 6.0 }
        };
        let t = super::motion::ease_out(super::motion::progress(self.start + self.exit, now, Self::ENTER));
        PlayLayer {
            stage: self.target,
            opacity: from.opacity + (1.0 - from.opacity) * t,
            offset: from.offset * (1.0 - t),
        }
    }
}

impl LanoriApp {
    pub(super) fn play_stage(&self) -> PlayStage {
        use PlayStage::*;
        let state = self.room_snap.state_name.as_str();
        if matches!(state, "room-closed" | "room-kicked" | "room-game-ended") {
            return Notice;
        }
        if let Some(hint) = Self::waiting_hint(state) {
            return Waiting(hint);
        }
        if state == "host-closing" || self.closing_view_at.is_some() || self.host_close.is_some() {
            let failed = self.host_close.as_ref().and_then(|close| close.error);
            if failed.is_none() && !self.closing_indicator_visible && self.departing_room.is_some() {
                return Room(true);
            }
            let (title, detail) = match failed {
                Some(CloseRoomError::Busy) => ("关闭房间失败", "房间状态繁忙，暂时无法关闭"),
                Some(CloseRoomError::RoomChanged) => ("关闭房间失败", "原房间已结束或已切换"),
                Some(CloseRoomError::Interrupted) => ("关闭房间失败", "关闭操作中断，未能确认房间已关闭"),
                None if self.room_snap.releasing_room => ("正在关闭房间", "正在释放网络连接"),
                None if self.room_snap.notifying_room => ("正在关闭房间", "正在通知房间成员"),
                None if state == "host-closing" => ("正在关闭房间", "正在结束房间服务"),
                None => ("正在关闭房间", "正在处理关闭请求"),
            };
            return Closing { title, detail, failed: failed.is_some() };
        }
        match state {
            "host-ok" => Room(true),
            "guest-ok" => Room(false),
            _ if self.room_start_pending => Waiting("正在准备房间"),
            _ => Lobby,
        }
    }

    pub(super) fn update_play_transition(&mut self, previous: PlayStage, now: Instant) {
        if !self.motion_enabled() || self.active_tab != super::NavTab::Play {
            self.play_transition = None;
            if self.host_close.is_none() {
                self.departing_room = None;
            }
            return;
        }
        let target = self.play_stage();
        if previous == target {
            return;
        }
        if matches!((previous, target),
            (PlayStage::Closing { .. }, PlayStage::Closing { .. }) |
            (PlayStage::Waiting(_), PlayStage::Waiting(_)))
        {
            if let Some(transition) = &mut self.play_transition {
                if transition.from.stage == previous {
                    transition.from.stage = target;
                }
                transition.target = target;
            }
            return;
        }
        let from = self.play_transition.as_ref().map_or(
            PlayLayer { stage: previous, opacity: 1.0, offset: 0.0 },
            |transition| transition.layer(now),
        );
        self.play_transition = Some(PlayTransition::new(now, from, target));
    }

    pub(super) fn play_transition_active(&self, now: Instant) -> bool {
        self.motion_enabled() && self.play_transition.as_ref()
            .is_some_and(|transition| !transition.finished(now))
    }

    pub(super) fn view_play(&self, focus: Option<&FocusRegions>) -> Element<'_, Message> {
        let current = self.play_stage();
        let now = Instant::now();
        let transition = self.play_transition.as_ref()
            .filter(|transition| self.play_transition_active(now) && transition.target == current);
        let layer = transition.map_or(
            PlayLayer { stage: current, opacity: 1.0, offset: 0.0 },
            |transition| transition.layer(now),
        );
        let interactive = transition.is_none();
        let content = self.play_layer(layer.stage, layer.stage == current, interactive, layer.opacity, focus);
        super::dialog::inert(super::dialog::slide(content, layer.offset), !interactive)
    }

    fn play_layer(
        &self, stage: PlayStage, current: bool, interactive: bool, opacity: f32, focus: Option<&FocusRegions>,
    ) -> Element<'_, Message> {
        match stage {
            PlayStage::Lobby => self.view_lobby(focus, opacity),
            PlayStage::Room(hosting) if current && self.host_close.is_none() => {
                self.view_room(&self.room_snap, &self.room_members, hosting, interactive, opacity)
            }
            PlayStage::Room(hosting) => self.departing_room.as_ref()
                .map_or_else(|| Space::new(Length::Fill, Length::Fill).into(),
                    |(snapshot, members)| self.view_room(snapshot, members, hosting, false, opacity)),
            PlayStage::Waiting(_) => Space::new(Length::Fill, Length::Fill).into(),
            PlayStage::Closing { title, detail, failed } => self.view_closing_room(title, detail, failed, current, opacity),
            PlayStage::Notice => Space::new(Length::Fill, Length::Fill).into(),
        }
    }

    pub(super) fn waiting_hint(state: &str) -> Option<&'static str> {
        match state {
            "host-scanning" => Some("请在 Minecraft 中点击对局域网开放"),
            "host-starting" => Some("正在建立加密通道"),
            "guest-connecting" | "guest-starting" => Some("正在连接房主"),
            _ => None,
        }
    }

    fn view_closing_room(
        &self, title: &'static str, detail: &'static str, failed: bool, active: bool, opacity: f32,
    ) -> Element<'_, Message> {
        let visual = self.visual();
        let animate = active && self.motion_enabled();
        let fade = move |color: Color| Color { a: color.a * opacity, ..color };
        let elapsed = self.closing_view_at.map_or(0.0, |start| {
            Instant::now().saturating_duration_since(start).as_secs_f32()
        });
        let spread = if animate && !failed {
            4.2 * super::motion::ease_out(elapsed / 0.34)
        } else {
            4.2
        };
        let icon = stack![
            Space::new(48, 48),
            super::dialog::slide_by(
                container(moving_icon(IconKind::LinkHalf(true), 42.0, visual.accent,
                    IconMotion { opacity, ..Default::default() })).center(48).into(),
                Vector::new(spread, -spread),
            ),
            super::dialog::slide_by(
                container(moving_icon(IconKind::LinkHalf(false), 42.0, visual.accent,
                    IconMotion { opacity: 0.70 * opacity, ..Default::default() })).center(48).into(),
                Vector::new(-spread, spread),
            ),
        ];
        let emblem = container(icon).center(61).style(move |_| container::Style {
            background: Some(Color { a: 0.12 * opacity, ..visual.accent }.into()),
            border: Border::default().rounded(16.0),
            ..Default::default()
        });
        let mut contents = column![
            emblem,
            column![
                text(title).size(23).color(fade(TEXT_PRIMARY)).align_x(Alignment::Center),
                text(detail).size(13).color(fade(TEXT_SECONDARY)).align_x(Alignment::Center),
            ].align_x(Alignment::Center).spacing(6),
        ].width(Length::Fill).align_x(Alignment::Center).spacing(16);
        if !failed {
            let track_width = 192.0;
            let segment_width = 48.0;
            let offset = if animate {
                let cycle = (elapsed / 1.2).rem_euclid(2.0);
                (track_width - segment_width) * super::motion::smoothstep(1.0 - (1.0 - cycle).abs())
            } else {
                (track_width - segment_width) * 0.5
            };
            let strip = |width, color: Color| container(Space::new(width, 4)).style(move |_| container::Style {
                background: Some(fade(color).into()),
                border: Border::default().rounded(2.0),
                ..Default::default()
            });
            contents = contents.push(stack![
                strip(track_width, Color { a: 0.18, ..visual.rim }),
                row![Space::with_width(offset), strip(segment_width, visual.accent)],
            ]);
        } else {
            let retry = self.host_close.as_ref().is_some_and(|close| {
                self.room_snap.state_name == "host-ok"
                    && self.room_snap.lifecycle_id.as_ref() == Some(&close.id)
            });
            let (label, message) = if retry {
                ("重试", Message::RetryHostClose)
            } else {
                ("返回", Message::DismissHostCloseError)
            };
            let action = |label, message| super::dialog::press_feedback(
                button(text(label).size(14)).padding([7, 17])
                    .style(move |theme, status| super::theme::button_opacity(outlined_button(theme, status), opacity))
                    .on_press(message).into(),
                1.0, animate,
            );
            let mut actions = row![action(label, message)].spacing(8);
            if retry {
                actions = actions.push(action("返回房间", Message::DismissHostCloseError));
            }
            contents = contents.push(actions);
        }
        let card = container(contents).width(338).padding([22, 20])
            .style(move |_| container::Style {
                background: Some(Color { a: 0.82 * opacity, ..visual.glass }.into()),
                border: Border { color: Color { a: 0.39 * opacity, ..visual.rim }, width: 1.0, radius: 20.0.into() },
                ..Default::default()
            });
        container(card).center(Length::Fill).into()
    }

    fn view_lobby(&self, focus: Option<&FocusRegions>, opacity: f32) -> Element<'_, Message> {
        let stacked = self.window_width < 490.0;
        let compact_height = (self.window_height * 0.21).clamp(55.0, 80.0);
        let glow = self.visual().glow;
        let now = std::time::Instant::now();
        let intro = self.startup_progress(now);
        // Tiny-Skia draws quad shadows outside its dirty rectangles.
        let modal_on_software = self.dialog.is_some() && matches!(
            crate::renderer::diagnostics::detect_render_backend(),
            crate::renderer::diagnostics::RenderBackendStatus::TinySkiaFallback { .. }
        );
        let entry = |label, icon, hue, creating, message| {
            let released = self.room_flash.filter(|(_, create)| *create == creating);
            let t = released.map_or(1.0, |(start, _)| super::motion::progress(start, now, super::ROOM_FEEDBACK_DURATION));
            let angle = 0.10 * (1.0 - super::motion::ease_out(t));
            let arrival = intro.map_or(1.0, |value| {
                let delay = if creating { 0.45 } else { 0.53 };
                super::motion::smoothstep((value - delay) / (0.96 - delay))
            });
            let style = room_button_style(glow, hue, 0.0);
            let visible = opacity * arrival;
            let entry = button(
                container(
                    row![
                        moving_icon(icon, if stacked { 24.0 } else { 32.0 }, TEXT_PRIMARY,
                            IconMotion { angle, opacity: visible, ..Default::default() }),
                        text(label)
                            .size(if stacked { 18 } else { 21 })
                            .wrapping(text::Wrapping::None)
                    ]
                    .spacing(15)
                    .align_y(Alignment::Center),
                )
                .height(Length::Fill)
                .align_y(Alignment::Center),
            )
            .width(if stacked {
                Length::Fill
            } else {
                Length::FillPortion(1)
            })
            .height(if stacked {
                compact_height
            } else {
                (self.window_height * 0.16).clamp(76.0, 117.0)
            })
            .padding([12, if stacked { 16 } else { 25 }])
            .style(move |theme, status| {
                let mut style = super::theme::button_opacity(style(theme, status), visible);
                if modal_on_software {
                    style.shadow.color.a = 0.0;
                }
                style
            })
            .on_press_maybe((!self.startup_locked()).then_some(message));
            let target = if creating {
                super::onboarding::Target::CreateRoom
            } else {
                super::onboarding::Target::JoinRoom
            };
            let entry = super::dialog::press_feedback(entry.into(), 1.0, self.motion_enabled() && !self.startup_locked());
            let entry = super::dialog::optical_focus(
                entry, focus, 0.97 + 0.03 * arrival, 1.0, 3.1 * (1.0 - arrival),
            );
            super::dialog::guide_target(entry, self.onboarding.targets(), target, 20.0)
        };
        let create = entry(
            "创建房间",
            IconKind::Create,
            self.visual().ribbon,
            true,
            Message::ClickCreateRoom,
        );
        let join = entry(
            "加入房间",
            IconKind::Join,
            self.visual().haze,
            false,
            Message::ClickShowJoin,
        );
        let rooms: Element<'_, Message> = if stacked {
            column![create, join].spacing(11).into()
        } else {
            row![create, join].spacing(14).into()
        };

        let content = container(rooms)
            .width(Length::Fill)
            .max_width((self.window_width * 0.83).clamp(288.0, 1050.0))
            .padding([8, 10]);
        container(content).center(Length::Fill).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lobby_enters_only_after_room_leaves_and_reversal_keeps_the_visible_sample() {
        let start = Instant::now();
        let room = PlayLayer { stage: PlayStage::Room(true), opacity: 1.0, offset: 0.0 };
        let transition = PlayTransition::new(start, room, PlayStage::Lobby);
        let at = |ms| start + Duration::from_millis(ms);
        let leaving = transition.layer(at(130));
        let reversed = PlayTransition::new(at(130), leaving, room.stage);
        assert_eq!(leaving.stage, room.stage);
        assert!(leaving.opacity > 0.0);
        assert_eq!(reversed.layer(at(130)).opacity, leaving.opacity);
        assert_eq!(reversed.layer(at(130)).offset, leaving.offset);

        let between = transition.layer(at(140));
        assert_eq!(between.stage, PlayStage::Lobby);
        assert_eq!(between.opacity, 0.0);
        assert!(transition.layer(at(200)).opacity > 0.0);
        assert!(!transition.finished(at(299)));
        assert!(transition.finished(at(300)));
    }
}
