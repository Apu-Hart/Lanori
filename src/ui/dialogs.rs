//! Modal dialog views layered over the live GPU blur backdrop

use crate::renderer::glass_shader::modal_glass_backdrop;
use crate::room_controller::room_name_error;
use crate::ui::dialog::{self, After as DialogAfter, Dialog, Kind as DialogKind};
use crate::ui::join_input::JoinError;
use crate::ui::theme::{
    DANGER, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, danger_button_style, glass_button_style,
    glass_input_style, glass_modal_style, primary_button_style,
};
use crate::ui::{Message, LanoriApp, home::PlayStage, room_panel};
use iced::widget::{Space, button, column, container, row, stack, text, text_input};
use iced::{Alignment, Border, Color, Element, Length, Padding};
use std::time::{Duration, Instant};

pub(super) const RELAY_MODAL_COUNTDOWN_SECS: u64 = 5;
const JOIN_OUTLINE_INSET: f32 = 2.0;
const JOIN_FOCUS_OUTLINE_WIDTH: f32 = 1.7;
const JOIN_FOCUS_TINT_ALPHA: f32 = 0.08;

#[derive(Clone, Debug)]
pub(super) struct RelayModalState {
    pub(super) opened_at: Instant,
    pub(super) room: Option<(String, u64)>,
}

impl RelayModalState {
    pub(super) fn remaining_secs(&self) -> u64 {
        let elapsed = self.opened_at.elapsed().as_secs();
        RELAY_MODAL_COUNTDOWN_SECS.saturating_sub(elapsed)
    }

    pub(super) fn is_ready(&self) -> bool {
        self.opened_at.elapsed() >= Duration::from_secs(RELAY_MODAL_COUNTDOWN_SECS)
    }
}

const CREATE_ERROR_HEIGHT: f32 = 22.0;
const CREATE_ERROR_EXPAND: Duration = Duration::from_millis(300);
const CREATE_ERROR_COLLAPSE: Duration = Duration::from_millis(250);
const CREATE_ERROR_FADE_IN: Duration = Duration::from_millis(140);
const CREATE_ERROR_FADE_OUT: Duration = Duration::from_millis(130);

#[derive(Clone, Copy, Default)]
pub(super) struct CreateErrorMotion {
    open: bool,
    from_height: f32,
    from_alpha: f32,
    started: Option<Instant>,
    label: Option<&'static str>,
}

impl CreateErrorMotion {
    pub(super) fn snap(&mut self, error: Option<&'static str>) {
        self.open = error.is_some();
        self.from_height = if self.open { CREATE_ERROR_HEIGHT } else { 0.0 };
        self.from_alpha = if self.open { 1.0 } else { 0.0 };
        self.started = None;
        self.label = error;
    }

    pub(super) fn sync(&mut self, error: Option<&'static str>, now: Instant, animate: bool) {
        if !animate {
            self.snap(error);
            return;
        }
        let next_open = error.is_some();
        if next_open {
            self.label = error;
        }
        if next_open == self.open {
            return;
        }
        let (height, alpha, _) = self.sample(now, error, true);
        self.open = next_open;
        self.from_height = height;
        self.from_alpha = alpha;
        self.started = Some(now);
    }

    pub(super) fn is_animating(&self) -> bool {
        self.started.is_some()
    }

    pub(super) fn advance(&mut self, now: Instant) {
        let Some(started) = self.started else {
            return;
        };
        let duration = if self.open { CREATE_ERROR_EXPAND } else { CREATE_ERROR_COLLAPSE };
        if now.saturating_duration_since(started) >= duration {
            self.started = None;
            self.from_height = if self.open { CREATE_ERROR_HEIGHT } else { 0.0 };
            self.from_alpha = if self.open { 1.0 } else { 0.0 };
            if !self.open {
                self.label = None;
            }
        }
    }

    pub(super) fn sample(
        &self,
        now: Instant,
        current_error: Option<&'static str>,
        animate: bool,
    ) -> (f32, f32, Option<&'static str>) {
        if !animate {
            return if current_error.is_some() {
                (CREATE_ERROR_HEIGHT, 1.0, current_error)
            } else {
                (0.0, 0.0, None)
            };
        }
        let target_height = if self.open { CREATE_ERROR_HEIGHT } else { 0.0 };
        let target_alpha = if self.open { 1.0 } else { 0.0 };
        let label = current_error.or(self.label);
        let Some(started) = self.started else {
            return (target_height, target_alpha, self.open.then_some(label).flatten());
        };
        let height_t = super::motion::progress(
            started,
            now,
            if self.open { CREATE_ERROR_EXPAND } else { CREATE_ERROR_COLLAPSE },
        );
        let height_curve = if self.open {
            // Subtle spring overshoot on expand without scaling modal contents
            let x = height_t - 1.0;
            let overshoot = 1.15;
            1.0 + (overshoot + 1.0) * x.powi(3) + overshoot * x * x
        } else {
            super::motion::ease_out(height_t)
        };
        let height = (self.from_height + (target_height - self.from_height) * height_curve).max(0.0);
        let alpha_t = super::motion::progress(
            started,
            now,
            if self.open { CREATE_ERROR_FADE_IN } else { CREATE_ERROR_FADE_OUT },
        );
        let alpha = (self.from_alpha + (target_alpha - self.from_alpha) * super::motion::ease_out(alpha_t))
            .clamp(0.0, 1.0);
        (height, alpha, label)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RoomFlow {
    Form(DialogKind, Option<&'static str>),
    Joining,
    Waiting(&'static str),
    Failed(&'static str),
}

pub(super) struct FlowChange {
    from: Option<RoomFlow>,
    to: Option<RoomFlow>,
    start: Instant,
    blend: f32,
    visibility: f32,
}

impl FlowChange {
    const FADE: Duration = Duration::from_millis(155);

    fn duration(&self) -> Duration {
        if matches!(self.to, Some(RoomFlow::Joining | RoomFlow::Waiting(_))) {
            Duration::from_millis(120)
        } else {
            Self::FADE
        }
    }

    pub(super) fn finished(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= self.duration()
    }

    fn progress(&self, now: Instant) -> f32 {
        super::motion::smoothstep(super::motion::progress(self.start, now, self.duration()))
    }

    fn blend(&self, now: Instant) -> f32 {
        self.blend + (1.0 - self.blend) * self.progress(now)
    }

    fn visibility(&self, now: Instant) -> f32 {
        self.visibility + (f32::from(self.to.is_some()) - self.visibility) * self.progress(now)
    }
}

pub(super) fn room_form(kind: DialogKind) -> bool {
    matches!(kind, DialogKind::Create | DialogKind::Join | DialogKind::CloseRoom | DialogKind::LeaveRoom(_)
        | DialogKind::Kick | DialogKind::Nickname | DialogKind::ThemeSelection
        | DialogKind::ReleaseUpdate | DialogKind::Announcement | DialogKind::DisableReleaseFeed(_))
}

impl LanoriApp {
    pub(super) fn room_flow(&self) -> Option<RoomFlow> {
        if let Some(dialog) = &self.dialog {
            if dialog.kind == DialogKind::Join && self.join_attempt.is_some() {
                return Some(RoomFlow::Joining);
            }
            return room_form(dialog.kind).then(|| {
                let notice = match dialog.kind {
                    // Keep Create Room and Nickname validation local so typing never triggers a modal crossfade
                    DialogKind::Create | DialogKind::Nickname => None,
                    DialogKind::Join => self.join_input.error.map(JoinError::message),
                    DialogKind::Kick => self.kick_prompt.as_ref().and_then(|prompt| prompt.error),
                    _ => None,
                };
                RoomFlow::Form(dialog.kind, notice)
            });
        }
        if self.active_tab != super::NavTab::Play {
            return None;
        }
        match self.play_stage() {
            PlayStage::Waiting(hint) => Some(RoomFlow::Waiting(hint)),
            PlayStage::Lobby => self.room_flow_error.map(RoomFlow::Failed),
            _ => None,
        }
    }

    pub(super) fn update_room_flow(&mut self, from: Option<RoomFlow>, now: Instant) {
        let to = self.room_flow();
        if to.is_none() && self.dialog.as_ref().is_some_and(|dialog| !room_form(dialog.kind)) {
            self.room_flow_change = None;
            self.room_panel_size.set(Default::default());
            return;
        }
        if from == to { return; }
        if !self.motion_enabled()
            || (from.is_none() && matches!(to, Some(RoomFlow::Form(..)))
                && self.room_flow_change.is_none())
        {
            self.room_flow_change = None;
            self.room_panel_size.set(Default::default());
            return;
        }
        let last = self.room_flow_change.as_ref();
        let visibility = last.map_or(f32::from(from.is_some()), |change| change.visibility(now));
        let reverse = last.filter(|change| change.from == to && change.to == from);
        let blend = reverse.map_or(0.0, |change| 1.0 - change.blend(now));
        let from = from.or_else(|| last.and_then(|change| change.from));
        if visibility == 0.0 {
            self.room_panel_size.set(Default::default());
        }
        self.room_flow_change = Some(FlowChange { from, to, start: now, blend, visibility });
    }

    pub(super) fn view_room_flow(&self, now: Instant) -> Option<Element<'_, Message>> {
        let live = self.room_flow();
        let change = self.room_flow_change.as_ref()
            .filter(|change| change.to == live && self.motion_enabled());
        let stage = live.or_else(|| change.and_then(|change| change.from))?;
        let previous = change
            .and_then(|change| change.from.zip(live))
            .filter(|(from, to)| from != to)
            .map(|(from, _)| from);
        let fade = if previous.is_some() { change.map_or(1.0, |change| change.blend(now)) } else { 1.0 };
        let show = change.map_or(1.0, |change| change.visibility(now));
        let show = if live.is_some() { show.max(0.12) } else { show };
        let visual = self.visual();
        let dialog = self.dialog.as_ref().filter(|dialog| room_form(dialog.kind));
        let opacity = dialog.map_or(1.0, |dialog| {
            let progress = dialog.progress(now);
            if matches!(dialog.phase, dialog::Phase::Opening(_)) {
                progress.max(0.12)
            } else {
                progress
            }
        });
        let panel_animate = self.motion_enabled()
            && !(matches!(stage, RoomFlow::Form(DialogKind::Create | DialogKind::Nickname, _))
                && previous.is_none());
        let panel = room_panel::view(self.room_parts(stage, now),
            previous.map(|from| self.room_parts(from, now)), &self.room_panel_size,
            panel_animate, live.is_some() && !dialog.is_some_and(Dialog::is_closing),
            show, fade, Color { a: 0.93, ..visual.glass }, Color { a: 0.42, ..visual.rim });
        let panel = if let Some(dialog) = dialog {
            dialog::morph(panel, dialog.scale_at(now), opacity, Color::TRANSPARENT)
        } else {
            panel
        };
        let panel = container(panel).padding(18).center(Length::Fill);
        let backdrop = match (stage, previous) {
            (RoomFlow::Form(kind, _), old) => {
                let opacity = if matches!(old, Some(RoomFlow::Form(..))) { show } else { show * fade };
                Some((kind, opacity))
            }
            (_, Some(RoomFlow::Form(kind, _))) => Some((kind, show * (1.0 - fade))),
            _ => None,
        };
        Some(if let Some((kind, backdrop_opacity)) = backdrop {
            let danger = matches!(kind, DialogKind::CloseRoom | DialogKind::LeaveRoom(_) | DialogKind::DisableReleaseFeed(_));
            stack![dialog::inert(modal_glass_backdrop(opacity * backdrop_opacity, danger, visual.night), true), panel].into()
        } else {
            panel.into()
        })
    }

    fn room_parts(&self, flow: RoomFlow, now: Instant) -> room_panel::Parts<'_> {
        let (body, actions, width) = match flow {
            RoomFlow::Form(DialogKind::Create, _) => {
                let (body, actions) = self.view_create_room(now);
                (body, actions, 408.0)
            }
            RoomFlow::Form(DialogKind::Join, error) => {
                let width = (self.window_width - 82.0).clamp(194.0, 455.0);
                let (body, actions) = self.view_join_room(width, now, error);
                (body, actions, width + 38.0 + 2.0 * JOIN_OUTLINE_INSET)
            }
            RoomFlow::Form(DialogKind::Kick, error) => {
                let (body, actions) = self.view_kick_confirmation(error);
                (body, actions, 344.0)
            }
            RoomFlow::Form(DialogKind::Nickname, _) => {
                let (body, actions) = self.view_nickname_prompt(now);
                (body, actions, 392.0)
            }
            RoomFlow::Form(DialogKind::ThemeSelection, _) => {
                (self.view_first_theme(), Space::new(0, 0).into(), 430.0)
            }
            RoomFlow::Form(kind @ (DialogKind::ReleaseUpdate | DialogKind::Announcement | DialogKind::DisableReleaseFeed(_)), _) => {
                let (body, actions) = self.view_release_panel(kind, now);
                (body, actions, self.release_panel_width(kind))
            }
            RoomFlow::Form(kind, _) => {
                let index = if let DialogKind::LeaveRoom(index) = kind { Some(index) } else { None };
                let (body, actions) = self.view_close_room(index);
                (body, actions, 310.0)
            }
            RoomFlow::Joining | RoomFlow::Waiting(_) => {
                let hint = if let RoomFlow::Waiting(hint) = flow { hint } else { "正在连接房主" };
                let body = column![
                    super::loader::view(self.motion_enabled()
                        && self.room_flow() == Some(flow)),
                    text(hint).size(15).color(TEXT_PRIMARY).align_x(Alignment::Center),
                ].spacing(10).align_x(Alignment::Center);
                let actions = if flow == RoomFlow::Joining {
                    self.join_actions()
                } else {
                    let can_cancel = self.join_attempt.map_or(
                        !self.close_room_pending && !self.room_start_pending && self.room_snap.attempt.is_some(),
                        |attempt| !attempt.cancelling,
                    );
                    button("取消").padding([8, 20]).style(glass_button_style)
                        .on_press_maybe(can_cancel.then_some(Message::LeaveRoom)).into()
                };
                (body.into(), actions, 376.0)
            }
            RoomFlow::Failed(reason) => {
                let body = column![text("无法建立房间").size(20), text(reason).size(14).color(TEXT_SECONDARY)]
                    .spacing(8).align_x(Alignment::Center);
                let back = button("返回大厅").padding([8, 20]).style(glass_button_style)
                    .on_press(Message::DismissRoomFlowError);
                (body.into(), back.into(), 332.0)
            }
        };
        room_panel::Parts { body, actions, width }
    }

    pub(super) fn view_dialog_panel(&self, dialog: &Dialog, now: Instant) -> Element<'_, Message> {
        let progress = dialog.progress(now);
        let scale_factor = dialog.scale_at(now);
        let horizontal = (self.window_width * 0.042).clamp(13.0, 28.0);
        let client = (self.window_width - 42.0).min(450.0);
        let vertical = (self.window_height * 0.047).clamp(12.0, 25.0);
        let panel = match dialog.kind {
            DialogKind::Create | DialogKind::Join | DialogKind::CloseRoom | DialogKind::LeaveRoom(_)
            | DialogKind::Kick | DialogKind::Nickname | DialogKind::ThemeSelection
            | DialogKind::ReleaseUpdate | DialogKind::Announcement | DialogKind::DisableReleaseFeed(_) => {
                unreachable!("room forms use the shared room panel")
            }
            DialogKind::Relay => self
                .relay_modal
                .as_ref()
                .map(|r| self.view_relay_modal(r))
                .unwrap_or_else(|| Space::new(0, 0).into()),
            DialogKind::RoomSettings => self.view_room_settings(),
            DialogKind::PortMap => self.view_port_map_modal(),
            DialogKind::Close => self.view_close(),
            DialogKind::ExitSave => self.view_exit_save(),
            DialogKind::StartupNotice => self.view_startup_notice(),
            DialogKind::SkinNotice => self.view_skin_notice(),
            DialogKind::RoomEnded => self.view_room_ended(),
        };
        let panel = if self.window_height < 430.0 {
            super::scroll::vertical(panel, Length::Shrink, self.motion_enabled()).into()
        } else {
            panel
        };
        let gpu_blur = crate::renderer::diagnostics::detect_render_backend().is_hardware_gpu();
        let surface = container(panel)
            .padding(Padding { top: vertical, bottom: vertical, left: horizontal, right: horizontal })
            .max_width(client)
            .style(move |theme| {
                let mut material = glass_modal_style(theme);
                let mut color = theme.palette().background;
                let alpha = (if gpu_blur { 0.88 } else { 0.995 }) * (0.80 + 0.20 * progress);
                color.a = alpha;
                material.background = Some(color.into());
                material
            });

        let elevation = container(surface)
            .max_width(client + 6.0)
            .padding(Padding {
                top: 1.0,
                right: 3.0,
                bottom: 5.0,
                left: 3.0,
            })
            .style(move |_| container::Style {
                background: Some(Color::from_rgba(0.10, 0.09, 0.08, 0.13 * progress).into()),
                border: Border {
                    radius: 29.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            });

        let responsive = dialog::responsive(elevation.into(), self.motion_enabled());
        let contents = dialog::inert(
            dialog::morph(responsive, scale_factor, progress, Color::TRANSPARENT),
            dialog.is_closing(),
        );
        container(contents).padding(18).center(Length::Fill).into()
    }

    fn view_skin_notice(&self) -> Element<'_, Message> {
        column![
            text("免责声明").size(22).color(TEXT_PRIMARY),
            text("皮肤资源来自 LittleSkin 和 Minecraft 官方相关服务，仅供浏览和下载。Lanori 不会主动上传你的皮肤，浏览缓存仅在本次会话中使用。")
                .size(14).color(TEXT_SECONDARY),
            button("我知道了").padding([9, 20])
                .style(exit_confirmation_style(true, false))
                .on_press(Message::DialogChoice(DialogAfter::AcknowledgeSkinNotice)),
        ]
        .spacing(15)
        .align_x(Alignment::Center)
        .into()
    }

    fn view_exit_save(&self) -> Element<'_, Message> {
        column![
            text("最新设置可能尚未保存").size(18).color(TEXT_PRIMARY),
            text(self.exit_save_error.as_deref().unwrap_or_default()).size(14).color(TEXT_SECONDARY),
            row![
                button("仍然退出").padding([8, 14]).style(glass_button_style).animate_border(self.motion_enabled())
                    .on_press(Message::DialogChoice(DialogAfter::DiscardExit)),
                button("重试保存").padding([8, 14]).style(primary_button_style).animate_border(self.motion_enabled())
                    .on_press(Message::DialogChoice(DialogAfter::RetryExit)),
            ].spacing(10),
        ].spacing(12).into()
    }

    fn view_create_room(&self, now: Instant) -> (Element<'_, Message>, Element<'_, Message>) {
        let error = room_name_error(&self.room_name_input);
        let can_submit = error.is_none();
        let count = row![
            text("人数上限").size(14),
            Space::with_width(Length::Fill),
            button("−")
                .padding([5, 10])
                .style(glass_button_style).animate_border(self.motion_enabled())
                .on_press(Message::AdjustRoomMaxPlayers(-1)),
            text(self.room_max_players.to_string()).size(15),
            button("+")
                .padding([5, 10])
                .style(glass_button_style).animate_border(self.motion_enabled())
                .on_press(Message::AdjustRoomMaxPlayers(1)),
        ]
        .spacing(9)
        .align_y(Alignment::Center);

        let (face, scale) = self.dice.map_or((0, 1.0), |(at, face)| {
            let t = super::motion::progress(at, Instant::now(), Duration::from_millis(380));
            if !self.motion_enabled() || t >= 1.0 {
                return (face, 1.0);
            }
            let rolling = (t * 9.0) as usize;
            let shown = if t < 0.68 { (face + rolling + 1) % 6 } else { face };
            let pulse = (t * std::f32::consts::TAU * 1.25).sin() * (1.0 - t);
            (shown, 1.0 - 0.22 * pulse)
        });
        let dice = button(dialog::scale(super::icons::button_icon(
            super::icons::IconKind::Dice(face as u8), 19.0
        ), scale, Color::TRANSPARENT))
            .padding(8)
            .style(glass_button_style).animate_border(self.motion_enabled())
            .on_press(Message::RollRoomName);
        let (error_height, error_alpha, error_label) =
            self.create_error_motion.sample(now, error, self.motion_enabled());
        let mut name_field = column![
            row![
                text_input("房间名字", &self.room_name_input)
                    .id(text_input::Id::new("room-name"))
                    .on_input(Message::RoomNameChanged)
                    .on_submit_maybe(can_submit.then_some(Message::DialogChoice(DialogAfter::Create)))
                    .animate_focus(self.motion_enabled())
                    .validation_color(error.map(|_| DANGER))
                    .padding([8, 12])
                    .style(glass_input_style),
                dice,
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ];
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
            name_field = name_field.push(error_row);
        }

        let body = column![text("创建房间").size(22), name_field, count].spacing(14);
        let actions = row![
            Space::with_width(Length::Fill),
            button("取消").padding([8, 12]).style(glass_button_style).animate_border(self.motion_enabled())
                .on_press(Message::DialogChoice(DialogAfter::Dismiss)),
            button("确认").padding([8, 14]).style(primary_button_style).animate_border(self.motion_enabled())
                .on_press_maybe(can_submit.then_some(Message::DialogChoice(DialogAfter::Create))),
        ].spacing(8);
        (body.into(), actions.into())
    }

    fn view_join_room(&self, available: f32, now: Instant, error: Option<&'static str>) -> (Element<'_, Message>, Element<'_, Message>) {
        let width = available.clamp(194.0, 455.0);
        let gap = (width * 0.012).clamp(3.0, 6.0);
        let slash = (width * 0.043).clamp(10.0, 18.0);
        let cell_width = (width - slash - 9.0 * gap) / 9.0;
        let height = (width * 0.115).clamp(36.0, 49.0);
        let visual = self.visual();
        let cell_left = |position: f32| {
            position * (cell_width + gap) + position.min(1.0) * (slash + gap)
        };
        let focus_left = (!self.join_input.selected)
            .then(|| cell_left(self.join_input.focus_position(now)));
        let cell = |index| {
            let border_alpha = focus_left.map_or(1.0, |left| (left - cell_left(index as f32)).abs().min(1.0));
            self.join_cell(index, cell_width, height, now, border_alpha)
        };
        let mut cells = row![cell(0)].spacing(gap).align_y(Alignment::Center)
            .push(container(text("/").size(18).color(TEXT_MUTED)).center_x(slash));
        for index in 1..9 {
            cells = cells.push(cell(index));
        }
        // The overlay scissor rounds to physical pixels, so the stroke needs room on every edge.
        let inset = JOIN_OUTLINE_INSET;
        let mut input = stack![container(cells).padding(inset)]
            .width(width + 2.0 * inset).height(height + 2.0 * inset);
        if let Some(left) = focus_left {
            let tint = if self.join_input.error.is_some() { DANGER } else { visual.accent };
            let outline = container(Space::new(cell_width, height))
                .style(move |_| container::Style {
                    border: Border {
                        color: tint,
                        width: JOIN_FOCUS_OUTLINE_WIDTH,
                        radius: 10.0.into(),
                    },
                    ..Default::default()
                });
            input = input.push(dialog::inert(container(outline).padding(Padding {
                top: inset, left: left + inset, ..Padding::ZERO
            }).into(), true));
        }
        let input = dialog::slide(input.into(), self.join_input.error_offset(now));
        let mut body = column![
            text("加入房间").size(22),
            input,
        ].spacing(14).align_x(Alignment::Center);
        if let Some(error) = error {
            let color = if self.join_input.error.map(JoinError::message) == Some(error) {
                DANGER
            } else {
                Color::TRANSPARENT
            };
            body = body.push(text(error).size(13).color(color));
        }
        (body.into(), self.join_actions())
    }

    fn join_actions(&self) -> Element<'_, Message> {
        let can_cancel = self.join_attempt.is_none_or(|attempt| !attempt.cancelling);
        let cancel = button(container(text("取消")).center(Length::Fill))
            .width(102).height(38).padding(0).style(super::theme::outlined_button).animate_border(self.motion_enabled())
            .on_press_maybe(can_cancel.then_some(Message::DialogChoice(DialogAfter::Dismiss)));
        let join = button(container(text("加入")).center(Length::Fill))
            .width(102).height(38).padding(0).style(super::theme::outlined_join_button).animate_border(self.motion_enabled())
            .on_press_maybe(self.can_submit_join().then_some(Message::SubmitJoinRoom));
        row![cancel, join].spacing(12).into()
    }

    fn join_cell(
        &self, index: usize, width: f32, height: f32, now: Instant, border_alpha: f32,
    ) -> Element<'_, Message> {
        let value = self.join_input.character(index);
        let selected = self.join_input.selected && value.is_some();
        let focused = !self.join_input.selected && index == self.join_input.focus.min(8);
        let error = self.join_input.error.is_some();
        let glyph = container(text(value.map(|ch| ch.to_string()).unwrap_or_default())
            .color(if value.is_some() { TEXT_PRIMARY } else { TEXT_MUTED })
            .size((width * 0.56).clamp(11.0, 22.0)))
            .center_x(width).center_y(height);
        let motion = dialog::scale(glyph.into(), self.join_input.scale(index, now), Color::TRANSPARENT);
        button(motion).padding(0).style(move |theme, status| {
            let theme_accent = theme.palette().primary;
            let accent = if error { DANGER } else { theme_accent };
            let brightness = match status {
                button::Status::Hovered => if selected { 0.78 } else { 0.68 },
                button::Status::Pressed => 0.60,
                _ if selected => 0.73,
                _ => 0.53,
            };
            let mut background = super::theme::join_background(theme, brightness);
            if focused {
                // Composite the tint into the glass fill before drawing the glyph.
                let alpha = background.a + (1.0 - background.a) * JOIN_FOCUS_TINT_ALPHA;
                background = Color {
                    a: alpha,
                    ..super::appearance::mix(background, theme_accent, JOIN_FOCUS_TINT_ALPHA / alpha)
                };
            }
            button::Style {
                background: Some(background.into()),
                border: Border {
                    color: Color { a: (if selected { 0.88 } else { 0.57 }) * border_alpha, ..accent },
                    width: 1.0,
                    radius: 10.0.into(),
                },
                text_color: TEXT_PRIMARY,
                ..Default::default()
            }
        }).on_press(Message::JoinCellFocus(index)).into()
    }

    fn view_kick_confirmation(&self, error: Option<&'static str>) -> (Element<'_, Message>, Element<'_, Message>) {
        let Some(prompt) = &self.kick_prompt else {
            return (Space::new(0, 0).into(), Space::new(0, 0).into());
        };
        let mut body = column![
            text(format!("确定踢出「{}」？", prompt.name))
                .size(18).shaping(text::Shaping::Advanced).align_x(Alignment::Center),
        ].spacing(8).align_x(Alignment::Center);
        if let Some(error) = error {
            body = body.push(text(error).size(13).color(DANGER));
        }
        let cancel = button("取消").padding([7, 15]).style(super::theme::outlined_button)
            .on_press_maybe((!prompt.pending).then_some(Message::DialogChoice(DialogAfter::Dismiss)));
        let kick = button(if prompt.pending { "踢出中" } else { "踢出" }).padding([7, 15])
            .style(|theme, status| {
                let mut style = super::theme::outlined_danger(theme, status);
                style.background = None;
                style
            })
            .on_press_maybe((!prompt.pending).then_some(Message::ConfirmKick));
        (body.into(), row![cancel, kick].spacing(10).into())
    }

    fn view_room_ended(&self) -> Element<'_, Message> {
        let message = match self.room_snap.state_name.as_str() {
            "room-kicked" => "你被房主踢出了房间",
            _ => "房主麻麻叫开饭了,关闭了房间",
        };
        column![
            text(message).size(19).align_x(Alignment::Center),
            button("返回大厅").padding([8, 18])
                .style(super::theme::outlined_danger)
                .animate_border(self.motion_enabled())
                .on_press(Message::DialogChoice(DialogAfter::ReturnToLobby)),
        ]
        .align_x(Alignment::Center)
        .spacing(17)
        .into()
    }

    fn view_close_room(&self, guest_index: Option<u32>) -> (Element<'_, Message>, Element<'_, Message>) {
        let title = text(if guest_index.is_some() { "要离开房间吗？" } else { "要关闭房间吗？" }).size(22);
        let actions = row![
            button("要").padding([9, 20]).style(super::theme::outlined_danger)
                .animate_border(self.motion_enabled())
                .on_press(Message::DialogChoice(guest_index.map_or(DialogAfter::CloseRoom, DialogAfter::LeaveRoom))),
            button("不要").padding([9, 20]).style(glass_button_style)
                .animate_border(self.motion_enabled()).on_press(Message::DialogChoice(DialogAfter::Dismiss)),
        ].spacing(9);
        (title.into(), actions.into())
    }

    fn view_close(&self) -> Element<'_, Message> {
        column![
            text(self.exit_room.map_or("要退出 Lanori 吗？", |(_, prompt)| prompt)).size(22).color(TEXT_PRIMARY),
            row![
                button("不要")
                    .padding([9, 20])
                    .style(exit_confirmation_style(false, self.exit_keyboard_focus == Some(false)))
                    .on_press(Message::DialogChoice(DialogAfter::Dismiss)),
                button("要")
                    .padding([9, 20])
                    .style(exit_confirmation_style(true, self.exit_keyboard_focus == Some(true)))
                    .on_press(Message::DialogChoice(DialogAfter::Exit)),
            ]
            .spacing(9),
        ]
        .spacing(19)
        .align_x(Alignment::Center)
        .into()
    }

    fn view_room_settings(&self) -> Element<'_, Message> {
        let Some(editor) = &self.room_settings else { return Space::new(0, 0).into() };
        let animate = self.motion_enabled();
        let mut body = column![text("房间设置").size(22)].spacing(13).width(310);
        if editor.hosting {
            let name_error = room_name_error(&editor.name);
            let minimum = self.minimum_room_capacity();
            let mut name = text_input("房间名称", &editor.name)
                .padding([8, 12]).animate_focus(animate).style(glass_input_style)
                .validation_color(name_error.map(|_| DANGER));
            if !editor.saving {
                name = name.on_input(Message::EditRoomSettingsName);
            }
            body = body.push(column![text("房间名称").size(14), name].spacing(6)).push(row![
                text("人数上限").size(14),
                Space::with_width(Length::Fill),
                button("−").padding([5, 10]).style(glass_button_style).animate_border(animate)
                    .on_press_maybe((!editor.saving && editor.capacity > minimum)
                        .then_some(Message::EditRoomSettingsCapacity(-1))),
                text(editor.capacity.to_string()).size(15),
                button("+").padding([5, 10]).style(glass_button_style).animate_border(animate)
                    .on_press_maybe((!editor.saving && editor.capacity < crate::room_controller::MAX_ROOM_CAPACITY)
                        .then_some(Message::EditRoomSettingsCapacity(1))),
            ].spacing(9).align_y(Alignment::Center));
            if let Some(error) = editor.error.or(name_error) {
                body = body.push(text(error).size(13).color(DANGER));
            }
        }
        body.push(self.relay_setting(1.0))
            .push(row![
                Space::with_width(Length::Fill),
                button(if editor.saving { "保存中…" } else { "完成" })
                    .padding([9, 22]).style(primary_button_style).animate_border(animate)
                    .on_press_maybe((!editor.saving).then_some(Message::DialogChoice(DialogAfter::SaveRoomSettings))),
            ]).into()
    }

    fn view_relay_modal(&self, modal: &RelayModalState) -> Element<'_, Message> {
        let remaining = modal.remaining_secs();
        let ready = modal.is_ready();
        let confirm_label = if ready {
            "是".to_string()
        } else {
            format!("是 {remaining}s")
        };

        let mut confirm_btn = button(text(confirm_label).size(14).wrapping(text::Wrapping::None))
            .padding([11, 22])
            .style(primary_button_style).animate_border(self.motion_enabled());
        if ready {
            confirm_btn = confirm_btn.on_press(Message::RelayModalConfirm);
        }

        let decline_btn = button(
            text("否")
                .size(14)
                .wrapping(text::Wrapping::None),
        )
        .padding([11, 20])
        .style(glass_button_style).animate_border(self.motion_enabled())
        .on_press(Message::RelayModalDecline);

        column![
            text("是否开启联机互助？").size(22).color(TEXT_PRIMARY),
            text("开启后会占用部分上传带宽，帮助房间内的其他玩家联机")
                .size(14)
                .color(TEXT_SECONDARY),
            row![decline_btn, confirm_btn]
                .spacing(10)
                .align_y(Alignment::Center)
                .wrap(),
        ]
        .spacing(17)
        .into()
    }

    fn view_port_map_modal(&self) -> Element<'_, Message> {
        let cancel_btn = button(text("暂不开启").size(14).wrapping(text::Wrapping::None))
            .padding([11, 20])
            .style(glass_button_style).animate_border(self.motion_enabled())
            .on_press(Message::DialogChoice(DialogAfter::PortMap(false)));
        let ok_btn = button(text("授权并开启").size(14).wrapping(text::Wrapping::None))
            .padding([11, 22])
            .style(primary_button_style).animate_border(self.motion_enabled())
            .on_press(Message::DialogChoice(DialogAfter::PortMap(true)));

        column![
            text("自动端口映射").size(22).color(TEXT_PRIMARY),
            text("开启后将通过 PCP / NAT-PMP / UPnP 仅为已认证的联机传输端口申请有限租期映射，不开放游戏端口或路由器管理权限")
                .size(14)
                .color(TEXT_SECONDARY),
            row![cancel_btn, ok_btn]
                .spacing(10)
                .align_y(Alignment::Center)
                .wrap(),
        ]
        .spacing(17)
        .into()
    }
}


fn exit_confirmation_style(danger: bool, focused: bool) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |theme, _| {
        let mut style = if danger {
            danger_button_style(theme, button::Status::Active)
        } else {
            glass_button_style(theme, button::Status::Active)
        };
        if focused {
            style.border.color = theme.palette().primary;
            style.border.width = 1.0;
        }
        style
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_button_has_no_hover_or_press_override() {
        let theme = iced::Theme::Dark;
        for danger in [false, true] {
            let style = exit_confirmation_style(danger, false);
            let base = style(&theme, button::Status::Active);
            for state in [button::Status::Hovered, button::Status::Pressed] {
                let feedback = style(&theme, state);
                assert_eq!(feedback.background, base.background);
                assert_eq!(feedback.text_color, base.text_color);
                assert_eq!(feedback.border, base.border);
            }
            assert_eq!(exit_confirmation_style(danger, true)(&theme, button::Status::Active).border.width, 1.0);
        }
    }
}
