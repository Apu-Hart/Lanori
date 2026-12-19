use std::time::{Duration, Instant};

use iced::advanced::{Clipboard, Layout, Renderer as _, Shell, Widget, layout, overlay, renderer, widget::Tree};
use iced::{Border, Color, Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector, mouse};

use crate::renderer::glass_shader::{SettingsSurface, settings_glass_surface};

use super::{DOCK_TOP_PADDING, MAIN_BOTTOM_PADDING, Message, dock::DOCK_HEIGHT, motion, release};

const OPEN_DURATION: Duration = Duration::from_millis(205);
const CLOSE_DURATION: Duration = Duration::from_millis(145);
pub(super) const WIDTH: f32 = 214.0;
pub(super) const ROW_HEIGHT: f32 = 34.0;
pub(super) const PADDING: u16 = 5;
const HEIGHT: f32 = 3.0 * ROW_HEIGHT + 2.0 * PADDING as f32;
const GAP: f32 = 5.0;
const INSET: f32 = 8.0;

#[derive(Default)]
pub(super) struct SettingsMenu {
    anchor: Option<bool>,
    open: bool,
    position: f32,
    transition: Option<(Instant, f32)>,
    arrows: [Option<(Instant, f32)>; 2],
}

impl SettingsMenu {
    pub(super) fn toggle(&mut self, anchor: bool, animate: bool) {
        let now = Instant::now();
        self.advance(now);
        let open = self.anchor != Some(anchor) || !self.open;
        let angles = [self.arrow(false, now), self.arrow(true, now)];
        if self.anchor != Some(anchor) {
            self.position = 0.0;
        }
        self.anchor = Some(anchor);
        self.set_open(open, animate);
        self.retarget_arrows(angles, now, animate);
    }

    pub(super) fn close(&mut self, animate: bool) {
        if !animate {
            *self = Self::default();
        } else if self.open {
            let now = Instant::now();
            self.advance(now);
            let angles = [self.arrow(false, now), self.arrow(true, now)];
            self.set_open(false, true);
            self.retarget_arrows(angles, now, true);
        }
    }

    fn set_open(&mut self, open: bool, animate: bool) {
        self.open = open;
        if animate {
            self.transition = Some((Instant::now(), self.position));
        } else {
            self.position = f32::from(open);
            self.transition = None;
            if !open {
                self.anchor = None;
            }
        }
    }

    pub(super) fn accepts(&self, anchor: bool) -> bool {
        self.anchor == Some(anchor) && self.open
    }

    fn retarget_arrows(&mut self, from: [f32; 2], now: Instant, animate: bool) {
        self.arrows = [false, true].map(|anchor| {
            let current = from[usize::from(anchor)];
            (animate && (current - f32::from(self.accepts(anchor))).abs() > 0.001)
                .then_some((now, current))
        });
    }

    pub(super) fn arrow(&self, anchor: bool, now: Instant) -> f32 {
        let target = f32::from(self.accepts(anchor));
        self.arrows[usize::from(anchor)].map_or(target, |(start, from)| {
            from + (target - from) * motion::smoothstep(motion::progress(start, now, if target > from { OPEN_DURATION } else { CLOSE_DURATION }))
        })
    }

    pub(super) fn moving(&self) -> bool {
        self.transition.is_some() || self.arrows.iter().any(Option::is_some)
    }

    pub(super) fn advance(&mut self, now: Instant) {
        for arrow in &mut self.arrows {
            if arrow.is_some_and(|(start, _)| now.saturating_duration_since(start) >= OPEN_DURATION) {
                *arrow = None;
            }
        }
        let Some((start, from)) = self.transition else {
            return;
        };
        let target = f32::from(self.open);
        let duration = if self.open { OPEN_DURATION } else { CLOSE_DURATION };
        let t = motion::progress(start, now, duration.mul_f32((target - from).abs().max(0.1)));
        self.position = from + (target - from) * motion::ease_out(t);
        if t >= 1.0 {
            self.transition = None;
            if !self.open {
                self.anchor = None;
            }
        }
    }

    pub(super) fn attach<'a>(
        &self,
        anchor: bool,
        trigger: Element<'a, Message>,
        items: impl FnOnce() -> Element<'a, Message>,
        tint: Color,
        page_offset: Vector,
    ) -> Element<'a, Message> {
        if self.anchor != Some(anchor) {
            return trigger;
        }
        let height = HEIGHT * (0.94 + 0.06 * self.position);
        let opacity = motion::smoothstep(self.position);
        Element::new(Anchor {
            trigger,
            glass: settings_glass_surface(tint, SettingsSurface::Menu, Length::Fixed(height), opacity),
            items: items(),
            page_offset,
            open: self.open,
            height,
            opacity,
        })
    }
}

struct Anchor<'a> {
    trigger: Element<'a, Message>,
    glass: Element<'a, Message>,
    items: Element<'a, Message>,
    page_offset: Vector,
    open: bool,
    height: f32,
    opacity: f32,
}

impl Widget<Message, Theme, Renderer> for Anchor<'_> {
    fn children(&self) -> Vec<Tree> {
        [&self.trigger, &self.glass, &self.items]
            .map(Tree::new)
            .into()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&[&self.trigger, &self.glass, &self.items]);
    }

    fn size(&self) -> Size<Length> {
        self.trigger.as_widget().size()
    }

    fn layout(
        &self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.trigger
            .as_widget()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.trigger.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn on_event(
        &mut self,
        tree: &mut Tree,
        event: Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) -> iced::event::Status {
        self.trigger.as_widget_mut().on_event(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        )
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.trigger.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'_>,
        _: &Renderer,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        let [_, glass_tree, items_tree] = tree.children.as_mut_slice() else {
            return None;
        };
        Some(overlay::Element::new(Box::new(Popup {
            glass: &self.glass,
            items: &mut self.items,
            glass_tree,
            items_tree,
            anchor: layout.bounds() + (translation + self.page_offset),
            open: self.open,
            height: self.height,
            opacity: self.opacity,
        })))
    }
}

struct Popup<'a, 'b> {
    glass: &'a Element<'b, Message>,
    items: &'a mut Element<'b, Message>,
    glass_tree: &'a mut Tree,
    items_tree: &'a mut Tree,
    anchor: Rectangle,
    open: bool,
    height: f32,
    opacity: f32,
}

impl overlay::Overlay<Message, Theme, Renderer> for Popup<'_, '_> {
    fn layout(&mut self, renderer: &Renderer, viewport: Size) -> layout::Node {
        let usable_bottom = viewport.height - DOCK_HEIGHT - DOCK_TOP_PADDING - MAIN_BOTTOM_PADDING;
        let width = self.anchor.width.min((viewport.width - 2.0 * INSET).max(0.0));
        let below = self.anchor.y + self.anchor.height + GAP;
        let above = below + HEIGHT > usable_bottom && self.anchor.y - GAP - HEIGHT >= INSET;
        let top = if above {
            self.anchor.y - GAP - HEIGHT
        } else {
            below
        };
        let x = (self.anchor.x + self.anchor.width - width)
            .clamp(INSET, (viewport.width - width - INSET).max(INSET));
        let lift = (1.0 - self.opacity) * 4.0;
        let y = (top + if above { lift } else { -lift })
            .clamp(INSET, (usable_bottom - HEIGHT).max(INSET));
        let bounds = Size::new(width, HEIGHT);

        let glass_size = Size::new(width, self.height);
        let glass = self
            .glass
            .as_widget()
            .layout(
                self.glass_tree,
                renderer,
                &layout::Limits::new(glass_size, glass_size),
            )
            .move_to(Point::new(
                0.0,
                if above { HEIGHT - self.height } else { 0.0 },
            ));
        let items = self.items.as_widget().layout(
            self.items_tree,
            renderer,
            &layout::Limits::new(bounds, bounds),
        );
        layout::Node::with_children(bounds, vec![glass, items]).move_to(Point::new(x, y))
    }

    fn draw(
        &self,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        let mut children = layout.children();
        let glass = children.next().unwrap();
        let items = children.next().unwrap();
        let bounds = layout.bounds();
        if self.opacity > 0.0 {
            self.glass.as_widget().draw(
                self.glass_tree,
                renderer,
                theme,
                style,
                glass,
                cursor,
                &bounds,
            );
        }
        if self.opacity > 0.0 {
            let clip = glass.bounds();
            renderer.fill_quad(renderer::Quad {
                bounds: clip,
                border: Border {
                    color: Color { a: 0.37 * self.opacity, ..theme.palette().primary },
                    width: 1.0,
                    radius: 13.0.into(),
                },
                ..Default::default()
            }, Color::TRANSPARENT);
            let cursor = if self.open { cursor } else { mouse::Cursor::Unavailable };
            renderer.with_layer(clip, |renderer| {
                super::dialog::with_opacity(renderer, self.opacity, |renderer| {
                    self.items.as_widget().draw(self.items_tree, renderer, theme, style, items, cursor, &clip);
                });
            });
        }
    }

    fn on_event(
        &mut self,
        event: Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) -> iced::event::Status {
        use iced::event::Status::{Captured, Ignored};
        if self.open
            && matches!(
                &event,
                Event::Keyboard(iced::keyboard::Event::KeyPressed {
                    key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                    ..
                })
            )
        {
            shell.publish(Message::Release(release::Event::DismissSettingMenu));
            return Captured;
        }
        let cursor = match &event {
            Event::Touch(
                iced::touch::Event::FingerPressed { position, .. }
                | iced::touch::Event::FingerMoved { position, .. }
                | iced::touch::Event::FingerLifted { position, .. },
            ) => mouse::Cursor::Available(*position),
            _ => cursor,
        };
        let mut children = layout.children();
        let glass = children.next().unwrap();
        let items = children.next().unwrap();
        let pointer = matches!(event, Event::Mouse(_) | Event::Touch(_));
        let over = cursor.is_over(glass.bounds());
        if self.open
            && !over
            && matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Touch(iced::touch::Event::FingerPressed { .. })
            )
        {
            shell.publish(Message::Release(release::Event::DismissSettingMenu));
            return if cursor.is_over(self.anchor) {
                Captured
            } else {
                Ignored
            };
        }
        if self.open && self.opacity >= 0.35 {
            let bounds = layout.bounds();
            let status = self.items.as_widget_mut().on_event(
                self.items_tree,
                event,
                items,
                cursor,
                renderer,
                clipboard,
                shell,
                &bounds,
            );
            if status == Captured {
                return Captured;
            }
        }
        if self.open && pointer && over { Captured } else { Ignored }
    }

    fn is_over(&self, layout: Layout<'_>, _: &Renderer, position: Point) -> bool {
        self.open && layout.children().next().unwrap().bounds().contains(position)
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if !self.open || self.opacity < 0.35 {
            return mouse::Interaction::None;
        }
        self.items.as_widget().mouse_interaction(
            self.items_tree,
            layout.children().nth(1).unwrap(),
            cursor,
            viewport,
            renderer,
        )
    }
}
