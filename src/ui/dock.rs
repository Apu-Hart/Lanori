use crate::renderer::glass_shader::{FocusRegions, dock_glass_surface};
use crate::ui::icons::{IconKind, IconMotion, moving_button_icon};
use std::time::{Duration, Instant};
use crate::ui::theme::TEXT_PRIMARY;
use iced::widget::{Space, button, column, container, row, stack, text};
use iced::{Alignment, Border, Color, Element, Length, Padding, Shadow};

const ITEM_WIDTH: f32 = 76.0;
const ITEM_HEIGHT: f32 = 52.0;
const GAP: f32 = 9.0;
const INSET: f32 = 8.0;
pub(super) const DOCK_WIDTH: f32 = 4.0 * ITEM_WIDTH + 3.0 * GAP + 2.0 * INSET;
pub(super) const DOCK_HEIGHT: f32 = ITEM_HEIGHT + 2.0 * INSET;
const ITEM_FEEDBACK_DURATION: Duration = Duration::from_millis(130);
pub(super) const ICON_DURATION: Duration = Duration::from_millis(330);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavTab {
    Play,
    Skins,
    Settings,
    About,
}

impl NavTab {
    pub(super) const ALL: [Self; 4] = [Self::Play, Self::Skins, Self::Settings, Self::About];
}

#[derive(Clone, Copy)]
pub(super) struct IconAnimation {
    tab: NavTab,
    pub started: Instant,
    from: f32,
}

impl IconAnimation {
    pub fn start(tab: NavTab, now: Instant, previous: Option<Self>) -> Self {
        let from = previous.filter(|animation| animation.tab == tab)
            .map_or(0.0, |animation| animation.value(now));
        Self { tab, started: now, from }
    }

    fn value(self, now: Instant) -> f32 {
        let t = super::motion::progress(self.started, now, ICON_DURATION);
        if t >= 1.0 { return 0.0; }
        if self.tab == NavTab::Settings {
            // Eight identical teeth make each 45-degree step a resting position.
            let tooth = std::f32::consts::FRAC_PI_4;
            let start = self.from % tooth;
            return start + (3.0 * tooth - start) * super::motion::smoothstep(t);
        }
        if t < 0.38 {
            self.from + (1.0 - self.from) * super::motion::smoothstep(t / 0.38)
        } else {
            1.0 - super::motion::smoothstep((t - 0.38) / 0.62)
        }
    }
}

pub(super) struct DockMotion {
    pub intro: Option<f32>,
    pub icon: Option<IconAnimation>,
    pub now: Instant,
    pub enabled: bool,
}

pub(super) fn focus_entry(progress: f32) -> f32 {
    super::motion::smoothstep((progress - 0.51) / 0.43)
}

impl DockMotion {
    fn icon(&self, tab: NavTab, index: usize) -> IconMotion {
        let mut icon = IconMotion::default();
        if let Some(intro) = self.intro {
            icon.opacity = super::motion::smoothstep((intro - 0.53 - index as f32 * 0.043) / 0.29);
        }
        if self.enabled && let Some(animation) = self.icon.filter(|animation| animation.tab == tab) {
            let value = animation.value(self.now);
            match tab {
                NavTab::Play => icon.y = -3.5 * value,
                NavTab::Skins => icon.angle = -0.18 * value,
                NavTab::Settings => icon.angle = value,
                NavTab::About => icon.scale = 1.0 + 0.12 * value,
            }
        }
        icon
    }
}

pub(super) fn floating_dock<'a, Message: Clone + 'a>(
    active: NavTab,
    position: Option<f32>,
    keyboard_focus: Option<NavTab>,
    visual: super::appearance::Visual,
    available_width: f32,
    targets: Option<&super::onboarding::Targets>,
    on_select: impl Fn(NavTab) -> Message + Copy + 'a,
    motion: DockMotion,
    focus: Option<&FocusRegions>,
) -> Element<'a, Message> {
    let glow = visual.glow;
    let base_color = super::appearance::mix(TEXT_PRIMARY, visual.accent, 0.16);
    let width = available_width.min(DOCK_WIDTH);
    let gap = (width * 0.027).clamp(3.0, GAP);
    let item_width = ((width - 2.0 * INSET - 3.0 * gap) * 0.25).max(1.0);
    let item = |tab, kind, label, index| {
        let selection = position.map_or(f32::from(tab == active), |position| {
            (1.0 - (position - index as f32).abs()).max(0.0)
        });
        let color = super::appearance::mix(base_color, visual.accent, selection);
        let icon_motion = motion.icon(tab, index);
        let icon = container(moving_button_icon(kind, 19.0, IconMotion { opacity: 1.0, ..icon_motion }))
            .center_x(32).center_y(30);
        let contents = column![
            icon,
            text(label).size(12),
            container(Space::new(13.0, 2.0)).style(move |_| container::Style {
                background: (keyboard_focus == Some(tab)).then(|| Color { a: 0.86, ..glow }.into()),
                border: Border::default().rounded(2.0),
                ..Default::default()
            }),
        ]
        .width(Length::Fill)
        .align_x(Alignment::Center);
        let entry = button(contents)
            .width(item_width)
            .height(ITEM_HEIGHT)
            .padding([3, 0])
            .style(move |_, status| item_style(color, icon_motion.opacity, selection, status))
            .animate_content(motion.enabled.then_some(ITEM_FEEDBACK_DURATION))
            .on_press(on_select(tab));
        let target = match tab {
            NavTab::Skins => Some(super::onboarding::Target::Skins),
            NavTab::Settings => Some(super::onboarding::Target::Settings),
            _ => None,
        };
        match target {
            Some(target) => super::dialog::guide_target(entry.into(), targets, target, 15.0),
            None => Element::from(entry),
        }
    };
    let tabs = row![
        item(NavTab::Play, IconKind::Home, "主页", 0),
        item(NavTab::Skins, IconKind::Skin, "皮肤", 1),
        item(NavTab::Settings, IconKind::Settings, "设置", 2),
        item(NavTab::About, IconKind::About, "关于", 3),
    ]
    .spacing(gap);
    let entry = motion.intro.map_or(1.0, focus_entry);
    let surface = dock_glass_surface(width, DOCK_HEIGHT, visual.glass, entry);
    let mut dock = stack![container(surface).center_x(width).height(DOCK_HEIGHT)];
    if let Some(index) = position {
        let selected =
            container(Space::new(item_width, ITEM_HEIGHT)).style(move |_| container::Style {
                background: Some(Color { a: 0.17 * entry, ..glow }.into()),
                border: Border {
                    radius: 15.0.into(),
                    ..Border::default()
                },
                shadow: Shadow {
                    color: Color { a: 0.28 * entry, ..glow },
                    blur_radius: 13.0,
                    ..Default::default()
                },
                ..Default::default()
            });
        dock = dock.push(container(selected).padding(Padding {
            top: INSET,
            left: INSET + (item_width + gap) * index,
            ..Padding::ZERO
        }));
    }
    let dock = dock.push(container(tabs).padding(INSET))
        .width(width)
        .height(DOCK_HEIGHT);
    let blur = if entry > 0.0 { 2.7 * (1.0 - entry) } else { 0.0 };
    super::dialog::optical_focus(dock.into(), focus, 1.0, 1.0, blur)
}

fn item_style(color: Color, opacity: f32, selection: f32, status: button::Status) -> button::Style {
    let emphasis = match status {
        button::Status::Hovered => 1.0,
        button::Status::Pressed => 0.75,
        _ => 0.90 + 0.08 * selection,
    };
    button::Style {
        text_color: Color { a: opacity * emphasis, ..color },
        ..button::Style::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_feedback_only_moves_the_selected_icon() {
        let start = Instant::now();
        for selected in NavTab::ALL {
            let motion = DockMotion {
                intro: None, icon: Some(IconAnimation::start(selected, start, None)),
                now: start + Duration::from_millis(110), enabled: true,
            };
            for (index, tab) in NavTab::ALL.into_iter().enumerate() {
                let pose = motion.icon(tab, index);
                if tab != selected {
                    assert_eq!((pose.angle, pose.scale, pose.y), (0.0, 1.0, 0.0));
                    continue;
                }
                match tab {
                    NavTab::Play => assert!(pose.y < -3.0 && pose.scale == 1.0),
                    NavTab::Skins => assert!(pose.angle < -0.15),
                    NavTab::Settings => assert!(pose.angle > 0.5),
                    NavTab::About => assert!(pose.scale > 1.1 && pose.y == 0.0),
                }
                let repeated = IconAnimation::start(tab, motion.now, motion.icon);
                assert_eq!(repeated.value(motion.now), motion.icon.unwrap().value(motion.now));
                assert_eq!(repeated.value(motion.now + ICON_DURATION), 0.0);
            }
        }
    }

    #[test]
    fn gear_rotates_three_teeth_then_rests() {
        let now = Instant::now();
        let gear = IconAnimation::start(NavTab::Settings, now, None);
        let mut previous = 0.0;
        for ms in 1..330 {
            let frame = now + Duration::from_millis(ms);
            let angle = gear.value(frame);
            assert!(angle > previous && angle - previous < 0.012);
            let repeated = IconAnimation::start(NavTab::Settings, frame, Some(gear));
            let difference = angle - repeated.value(frame);
            assert!((difference * 8.0).sin().abs() < 0.00001);
            previous = angle;
        }
        assert!((previous.to_degrees() - 135.0).abs() < 0.01);
        assert_eq!(gear.value(now + ICON_DURATION), 0.0);
    }

    #[test]
    fn navigation_buttons_animate_hover_press_release_and_leave() {
        use super::super::appearance::ThemePreset;
        use iced::advanced::{Layout, Shell, clipboard, layout, renderer, widget::Tree};
        use iced::{Background, Event, Point, Rectangle, Size, Theme, Transformation, mouse, window};

        #[derive(Default)]
        struct Fill(Option<Color>);
        impl renderer::Renderer for Fill {
            fn start_layer(&mut self, _: Rectangle) {}
            fn end_layer(&mut self) {}
            fn start_transformation(&mut self, _: Transformation) {}
            fn end_transformation(&mut self) {}
            fn clear(&mut self) { self.0 = None; }
            fn fill_quad(&mut self, _: renderer::Quad, background: impl Into<Background>) {
                if let Background::Color(color) = background.into() { self.0 = Some(color); }
            }
        }

        for preset in [ThemePreset::Midnight, ThemePreset::Mulberry, ThemePreset::Moss] {
            for tab in NavTab::ALL {
                let color = preset.visual().accent;
                for (status, alpha) in [(button::Status::Active, 0.90), (button::Status::Hovered, 1.0),
                    (button::Status::Pressed, 0.75)] {
                    let style = item_style(color, 1.0, 0.0, status);
                    assert_eq!(style.text_color, Color { a: alpha, ..color });
                    assert!(style.background.is_none() && style.shadow.color.a == 0.0);
                }
                let mut item: Element<'_, NavTab, Theme, Fill> = button(Space::new(24, 24))
                    .style(move |_, status| item_style(color, 1.0, 0.0, status))
                    .animate_content(Some(ITEM_FEEDBACK_DURATION))
                    .on_press(tab).into();
                let mut tree = Tree::new(&item);
                let node = item.as_widget().layout(&mut tree, &Fill::default(),
                    &layout::Limits::new(Size::ZERO, Size::new(76.0, 52.0)));
                let layout = Layout::new(&node);
                let bounds = layout.bounds();
                let mut messages = Vec::new();
                let mut dispatch = |event, inside| {
                    let cursor = if inside { mouse::Cursor::Available(Point::new(5.0, 5.0)) }
                        else { mouse::Cursor::Unavailable };
                    let mut shell = Shell::new(&mut messages);
                    let mut fill = Fill::default();
                    let _ = item.as_widget_mut().on_event(&mut tree, event, layout, cursor, &fill,
                        &mut clipboard::Null, &mut shell, &bounds);
                    item.as_widget().draw(&tree, &mut fill, &Theme::Dark, &renderer::Style::default(),
                        layout, cursor, &bounds);
                    assert!(fill.0.is_none(), "Dock buttons must not draw a second background");
                    shell.redraw_request().is_some()
                };
                let frame = |ms| Event::Window(window::Event::RedrawRequested(
                    Instant::now() + Duration::from_millis(ms)));
                assert!(dispatch(Event::Mouse(mouse::Event::CursorEntered), true));
                assert!(dispatch(frame(45), true));
                assert!(!dispatch(frame(150), true));
                assert!(dispatch(Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)), true));
                assert!(dispatch(frame(65), true));
                assert!(dispatch(Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)), true));
                assert!(dispatch(frame(90), true));
                assert!(!dispatch(frame(250), true));
                assert!(dispatch(Event::Mouse(mouse::Event::CursorLeft), false));
                assert!(dispatch(frame(55), false));
                assert!(!dispatch(frame(200), false));

                let moved = Event::Mouse(mouse::Event::CursorMoved { position: Point::new(5.0, 5.0) });
                assert!(dispatch(moved.clone(), true));
                assert!(dispatch(frame(35), true));
                assert!(dispatch(moved.clone(), false));
                assert!(dispatch(frame(50), false));
                assert!(dispatch(moved, true));
                assert!(dispatch(frame(62), true));
                assert!(dispatch(Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)), true));
                dispatch(Event::Window(window::Event::Unfocused), false);
                dispatch(Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)), true);
                assert!(!dispatch(frame(300), false));
                assert_eq!(messages, [tab]);
            }
        }
    }
}
