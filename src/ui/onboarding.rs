use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use iced::widget::{Space, button, column, container, image, row, stack, text};
use iced::{Alignment, Color, Element, Length, Padding, Point, Rectangle, Size};
use serde::{Deserialize, Serialize};

use super::appearance::Visual;
use super::dock::NavTab;
use super::icons::{IconKind, IconMotion, icon_handle, moving_icon};
use crate::renderer::glass_shader::FocusRegions;
use super::motion;
use super::theme::{TEXT_PRIMARY, button_opacity, glass_button_style, glass_modal_style, primary_button_style};
use super::{Message, dialog};

const WELCOME_ENTER: Duration = Duration::from_millis(520);
const WELCOME_CHOICE: Duration = Duration::from_millis(220);
const WELCOME_LEAVE: Duration = Duration::from_millis(380);
const GUIDE_EXIT: Duration = Duration::from_millis(640);
const GUIDE_MOVE: Duration = Duration::from_millis(575);
const SETTINGS_ICON_TURN: Duration = Duration::from_secs(4);
const TARGET_WAIT: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Experience {
    New,
    Returning,
}

impl Experience {
    fn index(self) -> usize {
        usize::from(self == Self::Returning)
    }

    fn other(self) -> Self {
        match self {
            Self::New => Self::Returning,
            Self::Returning => Self::New,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    CreateRoom,
    JoinRoom,
    Skins,
    Settings,
}

struct Step {
    target: Target,
    page: NavTab,
    icon: IconKind,
    text: &'static str,
}

const STEPS: &[Step] = &[
    Step {
        target: Target::CreateRoom,
        page: NavTab::Play,
        icon: IconKind::Create,
        text: "在 Minecraft 中开放局域网世界，再来这里创建房间",
    },
    Step {
        target: Target::JoinRoom,
        page: NavTab::Play,
        icon: IconKind::Join,
        text: "输入邀请码，加入后在 Minecraft 的多人游戏列表中双击「点击加入房间」",
    },
    Step {
        target: Target::Skins,
        page: NavTab::Play,
        icon: IconKind::Skin,
        text: "在这里寻找喜欢的皮肤，预览并下载",
    },
    Step {
        target: Target::Settings,
        page: NavTab::Play,
        icon: IconKind::Settings,
        text: "选择喜欢的主题，让 Lanori 更合你的心意",
    },
];

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuideStatus {
    #[default]
    NotStarted,
    Active(Target),
    Paused(Target),
    Complete,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Progress {
    pub choice: Option<Experience>,
    pub guide: GuideStatus,
    pub theme_pending: bool,
}

pub(super) enum Scene {
    Startup,
    Welcome(Welcome),
    Guide(Guide),
    Main,
}

impl Scene {
    pub fn targets(&self) -> Option<&Targets> {
        match self {
            Self::Guide(guide) => Some(&guide.targets),
            _ => None,
        }
    }

    pub fn animating(&self, _now: Instant, animate_gear: bool) -> bool {
        match self {
            Self::Startup => true,
            Self::Welcome(welcome) => welcome.animating(),
            Self::Guide(guide) => {
                guide.waiting.is_some()
                    || guide.motion.is_some()
                    || guide.closing.is_some()
                    || (animate_gear
                        && guide.sample.is_some_and(|sample| {
                            STEPS[sample.copy].target == Target::Settings
                                && sample.copy_opacity > 0.0
                        }))
            }
            Self::Main => false,
        }
    }

    pub fn separate(&self) -> bool {
        matches!(self, Self::Startup | Self::Welcome(_))
    }

    pub fn blocks_main(&self) -> bool {
        !matches!(self, Self::Main)
    }
}

pub(super) struct Welcome {
    started: Instant,
    entered: bool,
    selected: Option<(Experience, Instant)>,
    pub focus: Option<Experience>,
    animate: bool,
}

impl Welcome {
    pub fn new(now: Instant, animate: bool) -> Self {
        Self {
            started: now,
            entered: !animate,
            selected: None,
            focus: None,
            animate,
        }
    }

    pub fn can_choose(&self) -> bool {
        self.entered && self.selected.is_none()
    }

    pub fn choose(&mut self, choice: Experience, now: Instant) -> bool {
        if !self.can_choose() {
            return false;
        }
        self.selected = Some((choice, now));
        true
    }

    pub fn next_focus(&mut self, backwards: bool) {
        self.focus = Some(self.focus.map_or(
            if backwards {
                Experience::Returning
            } else {
                Experience::New
            },
            Experience::other,
        ));
    }

    pub fn advance(&mut self, now: Instant) -> Option<Experience> {
        if !self.entered && now.saturating_duration_since(self.started) >= WELCOME_ENTER {
            self.entered = true;
        }
        self.selected.and_then(|(choice, start)| {
            (!self.animate || now.saturating_duration_since(start) >= WELCOME_CHOICE)
                .then_some(choice)
        })
    }

    fn animating(&self) -> bool {
        self.selected.is_some() || !self.entered
    }

    pub(super) fn entering(&self) -> bool {
        !self.entered
    }

    pub fn view(
        &self,
        visual: Visual,
        width: f32,
        height: f32,
        now: Instant,
        focus: Option<&FocusRegions>,
    ) -> Element<'static, Message> {
        let enter = if self.animate {
            motion::progress(self.started, now, WELCOME_ENTER)
        } else {
            1.0
        };
        let leaving = self.selected.map_or(0.0, |(_, start)| {
            if self.animate {
                motion::progress(start, now, WELCOME_CHOICE)
            } else {
                1.0
            }
        });
        let title_entry = motion::smoothstep(enter / 0.64);
        let title = text("欢迎使用")
            .size(if height < 460.0 { 29 } else { 34 })
            .color(faded(
                TEXT_PRIMARY,
                title_entry * (1.0 - motion::smoothstep(leaving)),
            ));
        let title = dialog::optical_focus(title.into(), focus, 1.0, 1.0, 2.7 * (1.0 - title_entry));
        let gap = (width * 0.065).clamp(16.0, 57.0);
        let card_width = (width * 0.34).min(242.0);
        let card_height = (height * 0.52).min(272.0);
        let cards = row![
            self.card(
                Experience::New,
                visual,
                card_width,
                card_height,
                enter,
                leaving,
                focus
            ),
            self.card(
                Experience::Returning,
                visual,
                card_width,
                card_height,
                enter,
                leaving,
                focus
            ),
        ]
        .spacing(gap);
        let body = column![title, cards].spacing(23).align_x(Alignment::Center);
        container(dialog::responsive(body.into(), self.animate && self.entered))
            .center(Length::Fill)
            .into()
    }

    #[allow(clippy::too_many_arguments)]
    fn card(
        &self,
        choice: Experience,
        visual: Visual,
        width: f32,
        height: f32,
        enter: f32,
        leaving: f32,
        focus_regions: Option<&FocusRegions>,
    ) -> Element<'static, Message> {
        let (label, icon, direction, hue) = match choice {
            Experience::New => ("我是新手", IconKind::Compass, -1.0, visual.ribbon),
            Experience::Returning => ("我是老手", IconKind::Bolt, 1.0, visual.haze),
        };
        let delay = 0.077 * choice.index() as f32;
        let entry = motion::smoothstep((enter - delay) / (1.0 - delay));
        let chosen = self.selected.is_some_and(|(selected, _)| selected == choice);
        let fade_out = if chosen {
            motion::smoothstep((leaving - 0.38) / 0.62)
        } else {
            motion::smoothstep(leaving)
        };
        let opacity = entry * (1.0 - fade_out);
        let zoom = 0.97 + 0.03 * entry;
        let glass = crate::renderer::glass_shader::welcome_glass_surface(
            Size::new(width, height), super::appearance::mix(visual.glass, hue, 0.32),
            direction * 7.0_f32.to_radians(), zoom, opacity, choice.index(),
        );
        let glyph_size = (width * 0.31).min(height * 0.36).min(51.0);
        let feedback = if chosen { motion::oscillation(leaving) } else { 0.0 };
        let glyph = moving_icon(icon, glyph_size, visual.accent, IconMotion {
            scale: 1.0 + 0.09 * feedback,
            opacity,
            ..Default::default()
        });
        let focused = self.focus == Some(choice);
        let focus = container(Space::new(18, 2)).style(move |_| container::Style {
            background: focused.then_some(Color { a: opacity, ..visual.accent }.into()),
            border: iced::Border::default().rounded(1.0),
            ..Default::default()
        });
        let content = container(
            column![
                glyph,
                text(label)
                    .size(if width < 132.0 { 16 } else { 22 })
                    .color(faded(TEXT_PRIMARY, opacity)),
                focus,
            ]
            .spacing(if height < 150.0 { 9 } else { 17 })
            .align_x(Alignment::Center),
        )
        .center(Length::Fill);
        let interactive = button(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(0)
            .style(|_, _| button::Style::default())
            .on_press_maybe(self.can_choose().then_some(Message::WelcomeChoose(choice)));
        let content = dialog::morph(interactive.into(), zoom, 1.0, Color::TRANSPARENT);
        let card = stack![glass, content].width(width).height(height);
        dialog::optical_focus(card.into(), focus_regions, 1.0, 1.0, 3.5 * (1.0 - entry))
    }
}

#[derive(Clone, Default)]
pub(super) struct Targets(Rc<Cell<[Option<Aperture>; STEPS.len()]>>);

impl Targets {
    pub fn record(&self, id: Target, bounds: Rectangle, viewport: Rectangle, radius: f32) {
        let Some(index) = STEPS.iter().position(|step| step.target == id) else {
            return;
        };
        let mut areas = self.0.get();
        areas[index] = bounds
            .intersection(&viewport)
            .filter(|visible| visible.width >= 12.0 && visible.height >= 12.0)
            .map(|visible| {
                Aperture {
                    bounds: visible,
                    radius,
                }
                .padded(7.0)
            });
        self.0.set(areas);
    }

    fn clear(&self) {
        self.0.set([None; STEPS.len()]);
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Aperture {
    bounds: Rectangle,
    radius: f32,
}

impl Aperture {
    fn padded(self, pad: f32) -> Self {
        Self {
            bounds: Rectangle {
                x: self.bounds.x - pad,
                y: self.bounds.y - pad,
                width: self.bounds.width + 2.0 * pad,
                height: self.bounds.height + 2.0 * pad,
            },
            radius: self.radius + pad,
        }
    }

    fn mix(self, other: Self, t: f32) -> Self {
        let blend = |a, b| a + (b - a) * t;
        Self {
            bounds: Rectangle {
                x: blend(self.bounds.x, other.bounds.x),
                y: blend(self.bounds.y, other.bounds.y),
                width: blend(self.bounds.width, other.bounds.width),
                height: blend(self.bounds.height, other.bounds.height),
            },
            radius: blend(self.radius, other.radius),
        }
    }
}

#[derive(Clone, Copy)]
struct Sample {
    aperture: Aperture,
    tip: Point,
    copy: usize,
    copy_opacity: f32,
    shade: f32,
}

struct Travel {
    start: Instant,
    from: Sample,
    to: Aperture,
}

pub(super) enum GuideTick {
    Pending,
    Missing(Target),
    Ended,
}

pub(super) fn first_target() -> Target {
    STEPS[0].target
}

#[derive(Clone, Copy)]
struct Exit {
    started: Instant,
    completed: bool,
    viewport: Size,
}

impl Exit {
    fn duration(self) -> Duration {
        if self.completed {
            GUIDE_EXIT
        } else {
            WELCOME_LEAVE
        }
    }
}

pub(super) struct Guide {
    index: usize,
    started: Instant,
    targets: Targets,
    waiting: Option<Instant>,
    motion: Option<Travel>,
    sample: Option<Sample>,
    closing: Option<Exit>,
    pub focus_back: bool,
    animate: bool,
}

impl Guide {
    pub fn start(target: Option<Target>, now: Instant, animate: bool) -> Self {
        let index = STEPS
            .iter()
            .position(|step| Some(step.target) == target)
            .unwrap_or(0);
        Self {
            index,
            started: now,
            targets: Targets::default(),
            waiting: Some(now),
            motion: None,
            sample: None,
            closing: None,
            focus_back: false,
            animate,
        }
    }

    pub fn page(&self) -> NavTab {
        STEPS[self.index].page
    }

    pub fn target(&self) -> Target {
        STEPS[self.index].target
    }

    pub fn is_last(&self) -> bool {
        self.index + 1 == STEPS.len()
    }

    pub fn is_closing(&self) -> bool {
        self.closing.is_some()
    }

    pub fn can_navigate(&self) -> bool {
        self.sample.is_some() && !self.is_closing()
    }

    pub fn close(&mut self, now: Instant, completed: bool, viewport: Size) {
        self.closing = Some(Exit {
            started: now,
            completed,
            viewport,
        });
        self.waiting = None;
        self.motion = None;
        self.focus_back = false;
    }

    pub fn invalidate(&mut self, now: Instant) {
        if self.closing.is_none() {
            self.targets.clear();
            self.waiting = Some(now);
        }
    }

    pub fn go(&mut self, forward: bool, now: Instant) -> bool {
        if self.is_closing() {
            return false;
        }
        let next = if forward {
            (self.index + 1).min(STEPS.len() - 1)
        } else {
            self.index.saturating_sub(1)
        };
        if next == self.index {
            return false;
        }
        self.index = next;
        self.waiting = Some(now);
        self.motion = None;
        self.focus_back &= self.index > 0;
        true
    }

    pub fn toggle_focus(&mut self) {
        self.focus_back = self.index > 0 && !self.focus_back;
    }

    pub fn advance(&mut self, now: Instant, viewport: Size) -> GuideTick {
        if let Some(exit) = self.closing {
            if !self.animate
                || self.sample.is_none()
                || now.saturating_duration_since(exit.started) >= exit.duration()
            {
                self.sample = None;
                self.targets.clear();
                return GuideTick::Ended;
            }
            return GuideTick::Pending;
        }
        if let Some(since) = self.waiting {
            if let Some(to) = self.targets.0.get()[self.index] {
                let open = Aperture {
                    bounds: Rectangle::with_size(viewport),
                    radius: 25.0,
                };
                let from = self.sample.unwrap_or(Sample {
                    aperture: open,
                    tip: tip_position(to.bounds, viewport),
                    copy: self.index,
                    copy_opacity: 0.0,
                    shade: 0.0,
                });
                self.motion = Some(Travel {
                    start: now,
                    from,
                    to,
                });
                self.waiting = None;
            } else if now.saturating_duration_since(since) >= TARGET_WAIT {
                return GuideTick::Missing(self.target());
            }
        }
        let Some(travel) = &self.motion else {
            return GuideTick::Pending;
        };
        let t = if self.animate {
            motion::progress(travel.start, now, GUIDE_MOVE)
        } else {
            1.0
        };
        let travel_progress = motion::smoothstep((t - 0.13) / 0.73);
        let widen = if travel.from.shade > 0.0 {
            25.0 * (std::f32::consts::PI * t).sin().powi(2)
        } else {
            0.0
        };
        let tip = tip_position(travel.to.bounds, viewport);
        let copy = if t < 0.36 {
            travel.from.copy
        } else {
            self.index
        };
        self.sample = Some(Sample {
            aperture: travel
                .from
                .aperture
                .mix(travel.to, travel_progress)
                .padded(widen),
            tip: Point::new(
                travel.from.tip.x + (tip.x - travel.from.tip.x) * travel_progress,
                travel.from.tip.y + (tip.y - travel.from.tip.y) * travel_progress,
            ),
            copy,
            copy_opacity: if travel.from.copy == self.index {
                travel.from.copy_opacity
                    + (1.0 - travel.from.copy_opacity) * motion::smoothstep((t - 0.18) / 0.34)
            } else if copy != self.index {
                travel.from.copy_opacity * (1.0 - motion::smoothstep(t / 0.34))
            } else {
                motion::smoothstep((t - 0.36) / 0.30)
            },
            shade: travel.from.shade + (1.0 - travel.from.shade) * motion::smoothstep(t / 0.73),
        });
        if t >= 1.0 {
            self.motion = None;
        }
        GuideTick::Pending
    }

    pub fn view(
        &self,
        viewport: Size,
        visual: Visual,
        now: Instant,
        animate_gear: bool,
    ) -> Option<Element<'static, Message>> {
        let mut sample = self.sample?;
        let tooltip_shade = sample.shade;
        let mut close = 0.0;
        if let Some(exit) = self.closing {
            let t = motion::progress(exit.started, now, exit.duration());
            if !self.animate || t >= 1.0 {
                return None;
            }
            close = motion::smoothstep(if exit.completed { t / 0.51 } else { t });
            if exit.completed {
                let base = if exit.viewport != viewport {
                    self.targets.0.get()[self.index].unwrap_or(sample.aperture)
                } else {
                    sample.aperture
                };
                let center = base.bounds.center();
                let x = center.x.abs().max((viewport.width - center.x).abs());
                let y = center.y.abs().max((viewport.height - center.y).abs());
                let radius = x.hypot(y) + 12.0;
                let circle = Aperture {
                    bounds: Rectangle::new(
                        Point::new(center.x - radius, center.y - radius),
                        Size::new(radius * 2.0, radius * 2.0),
                    ),
                    radius,
                };
                let expansion = motion::smoothstep((t - 0.12) / 0.85);
                sample.aperture = base.mix(circle, expansion);
                sample.shade *= 1.0 - motion::smoothstep((t - 0.94) / 0.06);
            } else {
                sample.aperture = sample.aperture.mix(
                    Aperture {
                        bounds: Rectangle::with_size(viewport),
                        radius: 25.0,
                    },
                    close,
                );
                sample.shade *= 1.0 - close;
            }
        }
        let shade = crate::renderer::glass_shader::spotlight_backdrop(
            sample.aperture.bounds,
            sample.aperture.radius,
            sample.shade,
        );
        if close >= 1.0 {
            return Some(shade);
        }
        let step = &STEPS[sample.copy];
        let alpha = sample.copy_opacity * (1.0 - close);
        let rotation = if animate_gear && step.target == Target::Settings {
            let turns = now.saturating_duration_since(self.started).as_secs_f64()
                / SETTINGS_ICON_TURN.as_secs_f64();
            turns.fract() as f32 * std::f32::consts::TAU
        } else {
            0.0
        };
        let content = row![
            image(icon_handle(step.icon, visual.accent))
                .width(26)
                .height(26)
                .rotation(rotation)
                .opacity(alpha),
            text(step.text)
                .size(14)
                .color(faded(TEXT_PRIMARY, alpha))
                .width(Length::Fill),
        ]
        .spacing(12)
        // Reserve two lines so wrapped instructions keep the footer in place.
        .height(36.4)
        .align_y(Alignment::Center);
        let chrome_alpha = tooltip_shade * (1.0 - close);
        let previous = (self.index > 0).then(|| {
            guide_button(
                "上一步",
                IconKind::Back,
                false,
                self.focus_back,
                chrome_alpha,
                (!self.is_closing()).then_some(Message::GuideStep(false)),
            )
        });
        let (label, icon) = if self.is_last() {
            ("完成", IconKind::Check)
        } else {
            ("下一步", IconKind::Forward)
        };
        let next = guide_button(
            label,
            icon,
            true,
            !self.focus_back,
            chrome_alpha,
            (!self.is_closing()).then_some(Message::GuideStep(true)),
        );
        let panel = container(
            column![
                content,
                row![
                    text(format!("{} / {}", self.index + 1, STEPS.len()))
                        .size(12)
                        .color(faded(TEXT_PRIMARY, chrome_alpha)),
                    Space::with_width(Length::Fill),
                ]
                .push_maybe(previous)
                .push(next)
                .spacing(7)
                .align_y(Alignment::Center),
            ]
            .spacing(13),
        )
        .padding([14, 16])
        .width(tip_width(viewport))
        .style(move |theme| {
            let mut style = glass_modal_style(theme);
            style.background = style
                .background
                .map(|background| background.scale_alpha(chrome_alpha));
            style.shadow.color.a *= chrome_alpha;
            style
        });
        let tip = dialog::scale(panel.into(), 1.0 - 0.14 * close, Color::TRANSPARENT);
        let overlay = container(tip).padding(Padding {
            top: sample.tip.y.max(0.0),
            left: sample.tip.x.max(0.0),
            ..Padding::ZERO
        });
        Some(stack![shade, overlay].into())
    }
}

fn tip_width(viewport: Size) -> f32 {
    (viewport.width - 36.0).clamp(1.0, 360.0)
}

fn tip_position(target: Rectangle, viewport: Size) -> Point {
    let width = tip_width(viewport);
    let height = if width < 300.0 { 134.0 } else { 106.0 };
    let top = target.y - height - 15.0;
    let below = target.y + target.height + 15.0;
    let bottom_limit = (viewport.height - height - 85.0).max(56.0);
    let y = if top >= 56.0 {
        top.min(bottom_limit)
    } else {
        below.min(bottom_limit)
    };
    Point::new(
        (target.center_x() - width * 0.5).clamp(18.0, (viewport.width - width - 18.0).max(18.0)),
        y,
    )
}

fn guide_button(
    label: &'static str,
    icon: IconKind,
    main: bool,
    focus: bool,
    alpha: f32,
    action: Option<Message>,
) -> iced::widget::Button<'static, Message> {
    let color = if main {
        super::theme::NIGHT
    } else {
        TEXT_PRIMARY
    };
    let content = row![
        image(icon_handle(icon, color))
            .width(14)
            .height(14)
            .opacity(alpha),
        text(label).size(12)
    ]
    .spacing(5)
    .align_y(Alignment::Center);
    let (content_width, button_width) = if main {
        (Length::Fill, Length::Fixed(76.0))
    } else {
        (Length::Shrink, Length::Shrink)
    };
    button(container(content).center_x(content_width))
    .width(button_width)
    .padding([6, 8])
    .style(move |theme, status| {
        let mut style = if main {
            primary_button_style(theme, status)
        } else {
            glass_button_style(theme, status)
        };
        if focus
            && status != button::Status::Disabled
            && let Some(iced::Background::Color(fill)) = style.background
        {
            style.background = Some(super::appearance::mix(fill, Color::WHITE, 0.21).into());
        }
        button_opacity(style, alpha)
    })
    .on_press_maybe(action)
}

fn faded(mut color: Color, amount: f32) -> Color {
    color.a *= amount.clamp(0.0, 1.0);
    color
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_and_exit_ignore_choices_until_the_presented_state_allows_them() {
        let now = Instant::now();
        let mut welcome = Welcome::new(now, true);
        let last_frame = now + WELCOME_ENTER;
        assert!(!welcome.choose(Experience::New, now));
        assert_eq!(welcome.advance(last_frame - Duration::from_millis(1)), None);
        assert!(!welcome.choose(Experience::New, last_frame));
        assert_eq!(welcome.advance(last_frame), None);
        assert!(welcome.choose(Experience::Returning, last_frame));
        assert!(!welcome.choose(Experience::New, last_frame));
        assert!(!welcome.can_choose());
        assert_eq!(welcome.advance(last_frame + WELCOME_CHOICE), Some(Experience::Returning));
    }

    #[test]
    fn reduced_motion_does_not_wait_for_artificial_times() {
        let now = Instant::now();
        let mut welcome = Welcome::new(now, false);
        assert!(welcome.can_choose());
        assert!(welcome.choose(Experience::New, now));
        assert_eq!(welcome.advance(now), Some(Experience::New));
    }

    #[test]
    fn first_guide_step_cannot_move_back_or_focus_previous() {
        let now = Instant::now();
        let mut guide = Guide::start(None, now, false);
        assert!(!guide.go(false, now));
        guide.toggle_focus();
        assert!(!guide.focus_back);

        assert!(guide.go(true, now));
        guide.toggle_focus();
        assert!(guide.focus_back);

        assert!(guide.go(false, now));
        assert_eq!(guide.target(), first_target());
        assert!(!guide.focus_back);
        assert!(!guide.go(false, now));
    }

    #[test]
    fn completed_guide_drops_the_tip_before_the_spotlight_finishes() {
        let now = Instant::now();
        let viewport = Size::new(980.0, 650.0);
        let visual = super::super::appearance::ThemePreset::Midnight.visual();
        let mut guide = Guide::start(Some(Target::Settings), now, true);
        let bounds = Rectangle::new(Point::new(550.0, 575.0), Size::new(80.0, 52.0));
        guide.targets.record(Target::Settings, bounds, Rectangle::with_size(viewport), 15.0);
        guide.advance(now, viewport);
        let closing = now + GUIDE_MOVE;
        guide.advance(closing, viewport);
        guide.close(closing, true, viewport);
        assert!(!guide.can_navigate());
        assert!(!guide.go(true, closing));
        assert!(guide.waiting.is_none() && guide.motion.is_none());

        let resized = Size::new(880.0, 590.0);
        let during_exit = closing + Duration::from_millis(400);
        guide.invalidate(during_exit);
        assert!(guide.waiting.is_none());
        assert!(matches!(guide.advance(during_exit, resized), GuideTick::Pending));
        let layer = guide.view(resized, visual, during_exit, true).unwrap();
        assert!(layer.as_widget().children().is_empty());

        let finished = closing + GUIDE_EXIT;
        assert!(guide.view(resized, visual, finished, true).is_none());
        assert!(matches!(guide.advance(finished, resized), GuideTick::Ended));
        assert!(guide.sample.is_none());
        assert!(guide.targets.0.get().iter().all(Option::is_none));
    }
}
