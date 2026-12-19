use std::time::{Duration, Instant};

use iced::widget::{Space, button, column, container, row, stack, text};
use iced::{Alignment, Border, Color, Element, Length, Padding, Point};

use crate::renderer::glass_shader::{PageGlass, page_glass};

use crate::room_controller::{MAX_ROOM_CAPACITY, Player, Roster};

use super::icons::{IconKind, IconMotion, icon_canvas, moving_icon};
use super::theme::{DANGER, SUCCESS, TEXT_PRIMARY, TEXT_SECONDARY, WARNING, outlined_button, outlined_danger};
use super::{Message, RoomStatusSnapshot, LanoriApp, dialog, motion};

const ROW_HEIGHT: f32 = 45.0;
const CELL_GAP: f32 = 10.0;
const MOVE_TIME: Duration = Duration::from_millis(280);
const FADE_TIME: Duration = Duration::from_millis(175);

#[derive(Clone, Default)]
pub(super) struct MemberList {
    room: Option<u32>,
    rows: Vec<Member>,
    count: usize,
    occupancy: f32,
    change: Option<(Instant, usize, f32)>,
    two_columns: bool,
    column_motion: Option<(Instant, f32)>,
}

#[derive(Clone)]
struct Member {
    player: Player,
    host: bool,
    gone: bool,
    at: Point,
    movement: Option<(Instant, Point)>,
    fade: Option<(Instant, f32)>,
}

impl Member {
    fn position(&self, now: Instant) -> Point {
        self.movement.map_or(self.at, |(started, from)| {
            let t = motion::ease_out(motion::progress(started, now, MOVE_TIME));
            Point::new(from.x + (self.at.x - from.x) * t, from.y + (self.at.y - from.y) * t)
        })
    }

    fn opacity(&self, now: Instant) -> f32 {
        let target = f32::from(!self.gone);
        self.fade.map_or(target, |(started, from)| {
            from + (target - from) * motion::smoothstep(motion::progress(started, now, FADE_TIME))
        })
    }
}

impl MemberList {
    pub fn sync(&mut self, room: u32, roster: Option<&Roster>, window_width: f32, now: Instant, animate: bool) {
        let Some(roster) = roster else {
            *self = Self::default();
            return;
        };
        let same_room = self.room == Some(room);
        if !same_room {
            *self = Self::default();
            self.room = Some(room);
        }
        let animate = animate && same_room;
        let count = roster.members.len();
        let two_columns = count >= 6 && window_width >= 800.0;
        if two_columns != self.two_columns {
            self.column_motion = animate.then(|| (now, self.column_fraction(now)));
            self.two_columns = two_columns;
        }
        if !animate {
            self.column_motion = None;
        }
        let columns = if two_columns { 2 } else { 1 };
        let occupancy = (count as f32 / roster.capacity.clamp(1, MAX_ROOM_CAPACITY) as f32)
            .clamp(0.0, 1.0);
        if !animate {
            self.change = None;
        }
        if self.count != count || self.occupancy != occupancy {
            let (old, blend, fill) = self.capacity_at(now);
            let displayed_count = if blend >= 0.5 { self.count } else { old };
            self.change = animate.then_some((now, displayed_count, fill));
            self.count = count;
            self.occupancy = occupancy;
        }

        for member in &mut self.rows {
            if !roster.members.iter().any(|player| player.id == member.player.id) && !member.gone {
                member.at = member.position(now);
                member.movement = None;
                member.fade = animate.then(|| (now, member.opacity(now)));
                member.gone = true;
            }
        }
        let host_id = roster.host_id();
        for (index, player) in roster.members.iter().enumerate() {
            let at = Point::new((index % columns) as f32, (index / columns) as f32 * ROW_HEIGHT);
            let host = Some(player.id.as_str()) == host_id;
            if let Some(member) = self.rows.iter_mut().find(|member| member.player.id == player.id) {
                if member.at != at {
                    member.movement = animate.then(|| (now, member.position(now)));
                    member.at = at;
                }
                if member.gone {
                    member.fade = animate.then(|| (now, member.opacity(now)));
                    member.gone = false;
                }
                member.player.clone_from(player);
                member.host = host;
            } else {
                self.rows.push(Member {
                    player: player.clone(), host, gone: false, at, movement: None,
                    fade: animate.then_some((now, 0.0)),
                });
            }
        }
        if !animate {
            self.rows.retain(|member| !member.gone);
            for member in &mut self.rows {
                member.movement = None;
                member.fade = None;
            }
        }
    }

    pub fn advance(&mut self, now: Instant) {
        for row in &mut self.rows {
            if row.movement.is_some_and(|(at, _)| now.saturating_duration_since(at) >= MOVE_TIME) {
                row.movement = None;
            }
            if row.fade.is_some_and(|(at, _)| now.saturating_duration_since(at) >= FADE_TIME) {
                row.fade = None;
            }
        }
        self.rows.retain(|row| !row.gone || row.fade.is_some());
        if self.column_motion.is_some_and(|(at, _)| now.saturating_duration_since(at) >= MOVE_TIME) {
            self.column_motion = None;
        }
        if self.change.is_some_and(|(at, _, _)| now.saturating_duration_since(at) >= MOVE_TIME) {
            self.change = None;
        }
    }

    pub fn animating(&self) -> bool {
        self.change.is_some() || self.column_motion.is_some()
            || self.rows.iter().any(|row| row.movement.is_some() || row.fade.is_some())
    }

    fn column_fraction(&self, now: Instant) -> f32 {
        let target = f32::from(self.two_columns);
        self.column_motion.map_or(target, |(start, from)| {
            from + (target - from) * motion::ease_out(motion::progress(start, now, MOVE_TIME))
        })
    }

    fn capacity_at(&self, now: Instant) -> (usize, f32, f32) {
        self.change.map_or((self.count, 1.0, self.occupancy), |(at, old, fill)| {
            let amount = motion::smoothstep(motion::progress(at, now, MOVE_TIME));
            (old, amount, fill + (self.occupancy - fill) * amount)
        })
    }
}

impl LanoriApp {
    pub(super) fn view_room<'a>(
        &'a self, snapshot: &'a RoomStatusSnapshot, members: &'a MemberList, hosting: bool, interactive: bool,
        opacity: f32,
    ) -> Element<'a, Message> {
        let now = Instant::now();
        let visual = self.visual();
        let roster = snapshot.roster.as_ref();
        let count = roster.map_or(0, |roster| roster.members.len());
        let capacity = roster.map_or(self.room_max_players, |roster| roster.capacity).min(MAX_ROOM_CAPACITY);
        let columns = members.column_fraction(now);
        let width = (468.0 + 226.0 * columns)
            .min((self.window_width - 2.0 * super::TITLE_SIDE_INSET - 28.0).max(1.0));
        let inner_width = width - 36.0;
        let animate = interactive && self.motion_enabled();
        let alert = snapshot.e2e_alert.is_some();

        let (old_count, blend, fill) = members.capacity_at(now);
        let count_text = |number, blend| {
            container(text(format!("{number} / {capacity}")).size(14)
                .color(fade(TEXT_SECONDARY, opacity * blend)).wrapping(text::Wrapping::None))
                .align_x(Alignment::End).width(78)
        };
        let mut tally = stack![count_text(count, if old_count == count { 1.0 } else { blend })];
        if old_count != count && blend < 1.0 {
            tally = tally.push(count_text(old_count, 1.0 - blend));
        }
        let heading = row![
            text(roster.map_or("当前房间", |roster| roster.room_name.as_str()))
                .shaping(text::Shaping::Advanced).size(18).line_height(iced::Pixels(20.0)).color(fade(TEXT_PRIMARY, opacity)).width(Length::Fill),
            tally.width(78),
        ].align_y(Alignment::Center).spacing(10).height(43);
        let track = |width, color: Color| {
            container(Space::new(width, 3)).style(move |_| container::Style {
                background: Some(fade(color, opacity).into()),
                border: Border::default().rounded(2.0),
                ..Default::default()
            })
        };
        let mut capacity_bar = stack![track(inner_width, fade(visual.rim, 0.21))];
        if fill > 0.0 {
            capacity_bar = capacity_bar.push(track(inner_width * fill, visual.accent));
        }

        let mut list_height = ROW_HEIGHT;
        for member in &members.rows {
            let shown = member.opacity(now);
            let height = if member.gone { ROW_HEIGHT * shown } else { ROW_HEIGHT };
            list_height = list_height.max(member.position(now).y + height);
        }
        let chrome = if alert { 180.0 } else { 136.0 };
        let viewport = list_height.min((self.page_height() - chrome - 16.0).max(ROW_HEIGHT));
        let scrolls = viewport + 0.5 < list_height;
        let list_width = inner_width - if scrolls { 16.0 } else { 0.0 };
        let cell = (list_width - CELL_GAP * columns) / (1.0 + columns);
        let entries = members.rows.iter().map(|member| {
            let point = member.position(now);
            let top = point.y + if member.gone { 0.0 } else { 3.0 * (1.0 - member.opacity(now)) };
            let left = point.x * (list_width - cell);
            container(dialog::inert(
                self.member_tile(member, snapshot, hosting, interactive, opacity, now),
                member.gone || !interactive,
            )).width(left + cell).padding(Padding { top, left, ..Padding::ZERO }).into()
        }).collect::<Vec<_>>();
        let list = stack(entries).width(list_width).height(list_height);
        let list: Element<'_, Message> = if scrolls {
            super::scroll::vertical(list, Length::Fixed(viewport), animate)
                .style(move |theme, status| {
                    let mut style = super::theme::glass_scrollable_style(theme, status);
                    style.vertical_rail.scroller.color.a *= opacity;
                    style
                }).into()
        } else {
            list.into()
        };

        let code = snapshot.room_code.as_deref();
        let label = code.map_or_else(|| "邀请码不可用".to_owned(), |code| {
            let short: String = code.chars().take(18).collect();
            if short.len() < code.len() { format!("{short}…") } else { short }
        });
        let copy_icon = if interactive && self.invite_copied_at.is_some() {
            IconKind::Check
        } else {
            IconKind::Copy
        };
        let copy = button(container(row![
            icon_canvas(copy_icon, 15.0, fade(visual.accent, opacity)),
            text(label).size(13),
        ].spacing(8).align_y(Alignment::Center)).center_y(Length::Fill))
            .height(34).padding([0, 9])
            .style(move |theme, status| super::theme::button_opacity(outlined_button(theme, status), opacity))
            .animate_border(animate)
            .on_press_maybe(code.filter(|_| interactive).map(|code| Message::CopyInvite(code.to_owned())));
        let settings = button(container(text("房间设置").size(13)).center_y(Length::Fill))
            .height(34).padding([0, 8])
            .style(move |theme, status| super::theme::button_opacity(outlined_button(theme, status), opacity))
            .animate_border(animate)
            .on_press_maybe(interactive.then_some(Message::OpenRoomSettings));
        let leave = button(container(text(if hosting { "关闭房间" } else { "离开房间" }).size(14)).center_y(Length::Fill))
            .height(34).padding([0, 13]).animate_border(animate)
            .style(move |theme, status| {
                let mut style = outlined_danger(theme, status);
                style.background = None;
                super::theme::button_opacity(style, opacity)
            })
            .on_press_maybe(interactive.then_some(Message::LeaveRoom));
        let mut body = column![
            heading, capacity_bar, list,
            row![copy, Space::with_width(Length::Fill), settings, leave].spacing(6).align_y(Alignment::Center)
        ].spacing(9);
        if alert {
            body = body.push(row![
                text("节点密钥变化 已阻断连接").size(13).color(fade(DANGER, opacity)),
                button("重新信任").padding([5, 9])
                    .style(move |theme, status| super::theme::button_opacity(outlined_danger(theme, status), opacity))
                    .on_press_maybe(interactive.then_some(Message::ResetE2eTrustClicked)),
            ].spacing(8).align_y(Alignment::Center).height(35));
        }
        let height = viewport + chrome;
        let panel = stack![
            page_glass(PageGlass::Room, visual.glass, width, height, opacity),
            container(body).width(width).height(height).padding([14, 18]),
        ].width(width).height(height);
        container(panel).center(Length::Fill).into()
    }

    fn member_tile<'a>(
        &'a self, member: &'a Member, snapshot: &'a RoomStatusSnapshot,
        hosting: bool, interactive: bool, opacity: f32, now: Instant,
    ) -> Element<'a, Message> {
        let amount = member.opacity(now) * opacity;
        let local_id = self.identity.as_ref().map(|id| id.public_key_hex.as_str());
        let local = local_id == Some(member.player.id.as_str());
        let name_override = self.room_nickname.as_ref()
            .filter(|edit| snapshot.in_nickname_room(edit.generation))
            .and_then(|edit| local_id.map(|id| (id, edit.name.as_str())));
        let tag = snapshot.roster.as_ref().and_then(|roster| duplicate_tag(roster, &member.player, name_override));
        let rtt = snapshot.member_rtt_ms.get(&member.player.id).copied();
        let accent = self.visual().accent;
        let icon = if member.host { IconKind::Crown } else { IconKind::Skin };
        let icon_color = if member.host { WARNING } else if local { accent } else { TEXT_SECONDARY };
        let mut name = row![
            text(display_name(&member.player, name_override)).shaping(text::Shaping::Advanced).size(14)
                .color(fade(TEXT_PRIMARY, amount)),
        ].spacing(5).align_y(Alignment::Center);
        if let Some(tag) = &tag {
            name = name.push(text(tag.clone()).size(10).color(fade(TEXT_SECONDARY, amount)));
        }
        let mut entry = row![
            moving_icon(icon, 19.0, icon_color, IconMotion { opacity: amount, ..Default::default() }),
            container(name).width(Length::Fill).clip(true),
            latency(local, rtt, amount),
        ].spacing(9).align_y(Alignment::Center);
        if hosting && !member.host && !local {
            let control = button(container(text("踢出").size(12)).center_y(Length::Fill))
                .height(27).padding([0, 8]).style(move |theme, status| {
                    let mut style = outlined_danger(theme, status);
                    style.background = None;
                    style.border.color.a *= amount;
                    style.text_color = fade(DANGER, amount);
                    style
                })
                .on_press_maybe(snapshot.lifecycle_id.as_ref()
                    .filter(|_| interactive && !member.gone)
                    .map(|room_id| Message::OpenKick {
                        room_id: room_id.clone(), member_id: member.player.id.clone(),
                    }));
            entry = entry.push(control);
        }
        container(entry).width(Length::Fill).center_y(ROW_HEIGHT).padding([0, 8]).into()
    }
}

fn display_name<'a>(player: &'a Player, name_override: Option<(&str, &'a str)>) -> &'a str {
    name_override.filter(|(id, _)| *id == player.id).map_or(&player.name, |(_, name)| name)
}

fn duplicate_tag(roster: &Roster, player: &Player, name_override: Option<(&str, &str)>) -> Option<String> {
    let name = display_name(player, name_override);
    let mut names = roster.members.iter().filter(|other| display_name(other, name_override) == name);
    if names.clone().nth(1).is_none() {
        return None;
    }
    names.position(|other| other.id == player.id).map(|index| format!("#{}", index + 1))
}

fn fade(color: Color, amount: f32) -> Color {
    Color { a: color.a * amount, ..color }
}

fn latency<'a>(local: bool, rtt: Option<f64>, amount: f32) -> Element<'a, Message> {
    const LATENCY_WIDTH: f32 = 58.0;
    if local {
        return Space::with_width(LATENCY_WIDTH).into();
    }
    let (value, color) = if let Some(ms) = rtt.filter(|ms| ms.is_finite() && *ms > 0.0) {
        let ms = ms.round();
        let color = if ms < 60.0 { SUCCESS }
            else if ms < 120.0 { Color::from_rgb(1.0, 0.87, 0.48) }
            else if ms < 200.0 { Color::from_rgb(1.0, 0.68, 0.42) }
            else { DANGER };
        (format!("{ms:.0} ms"), color)
    } else {
        ("–".into(), TEXT_SECONDARY)
    };
    container(text(value).size(11).color(fade(color, amount)))
        .width(LATENCY_WIDTH).align_x(Alignment::End).into()
}
