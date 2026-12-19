use std::cell::Cell;
use std::time::{Duration, Instant};

use iced::advanced::{
    Clipboard, Layout, Renderer as _, Shell, Widget, layout, renderer, widget::{Operation, Tree},
};
use iced::advanced::graphics::core::Transformation;
use iced::{Border, Color, Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, mouse};

use super::{Message, motion};

const INSET: f32 = 19.0;
const ACTION_GAP: f32 = 15.0;
const RESIZE_TIME: Duration = Duration::from_millis(270);

#[derive(Clone, Copy, Default)]
pub(super) struct PanelSize {
    natural: Option<Size>,
    changing: Option<(Instant, Size)>,
}

impl PanelSize {
    fn size(self, now: Instant) -> Size {
        let target = self.natural.unwrap_or(Size::ZERO);
        self.changing.map_or(target, |(started, from)| {
            let p = motion::ease_out(motion::progress(started, now, RESIZE_TIME));
            Size::new(from.width + (target.width - from.width) * p,
                from.height + (target.height - from.height) * p)
        })
    }

    fn observe(&mut self, desired: Size, now: Instant, animate: bool) -> Size {
        if !animate || self.natural.is_none() {
            self.changing = None;
        } else if self.natural.is_some_and(|current| {
            (current.width - desired.width).abs() > 0.5 || (current.height - desired.height).abs() > 0.5
        }) {
            self.changing = Some((now, self.size(now)));
        }
        self.natural = Some(desired);
        if self.changing.is_some_and(|(start, _)| now.saturating_duration_since(start) >= RESIZE_TIME) {
            self.changing = None;
        }
        self.size(now)
    }
}

pub(super) struct Parts<'a> {
    pub body: Element<'a, Message>,
    pub actions: Element<'a, Message>,
    pub width: f32,
}

pub(super) fn view<'a>(
    current: Parts<'a>, previous: Option<Parts<'a>>, frame: &'a Cell<PanelSize>,
    animate: bool, live: bool, show: f32, fade: f32, tint: Color, rim: Color,
) -> Element<'a, Message> {
    let width = current.width;
    let mut children = vec![current.body, current.actions];
    if let Some(previous) = previous {
        children.extend([previous.body, previous.actions]);
    }
    Element::new(Panel { children, width, frame, animate, live, show, fade, tint, rim })
}

struct Panel<'a> {
    children: Vec<Element<'a, Message>>,
    width: f32,
    frame: &'a Cell<PanelSize>,
    animate: bool,
    live: bool,
    show: f32,
    fade: f32,
    tint: Color,
    rim: Color,
}

impl Panel<'_> {
    fn body_layout(layout: Layout<'_>, index: usize) -> (Layout<'_>, f32) {
        let frame = layout.bounds();
        let body = layout.children().nth(index).expect("room panel child");
        let bounds = body.bounds();
        let bottom = if index % 2 == 0 {
            layout.children().nth(index + 1).expect("room panel actions").bounds().y - ACTION_GAP
        } else {
            frame.y + frame.height - INSET
        };
        let factor = ((frame.width - 2.0 * INSET) / bounds.width.max(1.0))
            .min((bottom - bounds.y).max(0.0) / bounds.height.max(1.0)).clamp(0.04, 1.0);
        (body, factor)
    }

    fn local_cursor(cursor: mouse::Cursor, bounds: Rectangle, scale: f32) -> mouse::Cursor {
        cursor.position().map_or(mouse::Cursor::Unavailable, |point| {
            let anchor = Point::new(bounds.center_x(), bounds.y);
            mouse::Cursor::Available(anchor + (point - anchor) * (1.0 / scale))
        })
    }
}

impl Widget<Message, Theme, Renderer> for Panel<'_> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<PanelSize>()
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }

    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.children);
    }

    fn layout(&self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        let available = limits.max();
        let width = self.width.min(available.width).max(1.0);
        let inner = (width - 2.0 * INSET).max(1.0);
        let max_height = (available.height - 2.0 * INSET).max(1.0);
        let mut nodes = self.children.iter().zip(tree.children.iter_mut()).map(|(child, state)| {
            child.as_widget().layout(state, renderer, &layout::Limits::new(Size::ZERO, Size::new(inner, max_height)))
        }).collect::<Vec<_>>();
        let body = nodes[0].size();
        let actions = nodes[1].size();
        let target = Size::new(
            (body.width.max(actions.width) + 2.0 * INSET).min(width),
            (body.height + actions.height + 2.0 * INSET + ACTION_GAP).min(available.height),
        );
        let mut frame = self.frame.get();
        let measured = frame.observe(target, Instant::now(), self.animate);
        self.frame.set(frame);
        let size = Size::new(measured.width.min(available.width), measured.height.min(available.height));
        for (index, child) in nodes.iter_mut().enumerate() {
            let x = (size.width - child.size().width) * 0.5;
            let y = if index % 2 == 0 { INSET } else { (size.height - INSET - child.size().height).max(INSET) };
            child.move_to_mut(Point::new(x, y));
        }
        layout::Node::with_children(size, nodes)
    }

    fn operate(
        &self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer, op: &mut dyn Operation,
    ) {
        if self.live {
            op.container(None, layout.bounds(), &mut |op| {
                for (index, child) in self.children.iter().take(2).enumerate() {
                    child.as_widget().operate(&mut tree.children[index], Self::body_layout(layout, index).0, renderer, op);
                }
            });
        }
    }

    fn on_event(
        &mut self, tree: &mut Tree, event: Event, layout: Layout<'_>, cursor: mouse::Cursor,
        renderer: &Renderer, clipboard: &mut dyn Clipboard, shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) -> iced::event::Status {
        let redraw = matches!(&event, Event::Window(iced::window::Event::RedrawRequested(_)));
        if redraw && self.animate && self.frame.get().changing.is_some() {
            shell.invalidate_layout();
            shell.request_redraw(iced::window::RedrawRequest::At(Instant::now() + Duration::from_millis(16)));
        }
        if !self.live {
            return iced::event::Status::Ignored;
        }
        let cursor = if cursor.is_over(layout.bounds()) { cursor } else { mouse::Cursor::Unavailable };
        for (index, child) in self.children.iter_mut().take(2).enumerate().rev() {
            let (child_layout, factor) = Self::body_layout(layout, index);
            let bounds = child_layout.bounds();
            let mapped = Self::local_cursor(cursor, bounds, factor);
            let prior_ime = redraw.then(|| shell.take_input_method()).flatten();
            let status = child.as_widget_mut().on_event(&mut tree.children[index], event.clone(),
                child_layout, mapped, renderer, clipboard, shell, viewport);
            if redraw {
                let input_method = shell.take_input_method().map(|mut request| {
                    request.caret.x = bounds.center_x() + (request.caret.x - bounds.center_x()) * factor;
                    request.caret.y = bounds.y + (request.caret.y - bounds.y) * factor;
                    request.caret.width *= factor;
                    request.caret.height *= factor;
                    request
                });
                if let Some(request) = input_method.or(prior_ime) {
                    shell.request_input_method(request);
                }
            }
            if status == iced::event::Status::Captured {
                return status;
            }
        }
        iced::event::Status::Ignored
    }

    fn mouse_interaction(
        &self, tree: &Tree, layout: Layout<'_>, cursor: mouse::Cursor, viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if !self.live || !cursor.is_over(layout.bounds()) {
            return mouse::Interaction::None;
        }
        self.children.iter().take(2).enumerate().rev().find_map(|(index, child)| {
            let (child_layout, factor) = Self::body_layout(layout, index);
            let cursor = Self::local_cursor(cursor, child_layout.bounds(), factor);
            let result = child.as_widget().mouse_interaction(&tree.children[index],
                child_layout, cursor, viewport, renderer);
            (result != mouse::Interaction::None).then_some(result)
        }).unwrap_or_default()
    }

    fn draw(
        &self, tree: &Tree, renderer: &mut Renderer, theme: &Theme, style: &renderer::Style,
        layout: Layout<'_>, cursor: mouse::Cursor, viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else { return };
        if self.show <= 0.0 { return; }
        super::dialog::with_opacity(renderer, self.show, |renderer| {
            renderer.fill_quad(renderer::Quad {
                bounds,
                border: Border { width: 1.0, radius: 22.0.into(), color: self.rim },
                ..Default::default()
            }, self.tint);
            renderer.with_layer(clip, |renderer| {
                for (index, child) in self.children.iter().enumerate().rev() {
                    let blend = if index < 2 { self.fade } else { 1.0 - self.fade };
                    if blend <= 0.0 { continue; }
                    let (node, factor) = Self::body_layout(layout, index);
                    let bounds = node.bounds();
                    let origin = Point::new(bounds.center_x(), bounds.y);
                    let transform = Transformation::translate(origin.x, origin.y)
                        * Transformation::scale(factor) * Transformation::translate(-origin.x, -origin.y);
                    let cursor = if self.live && index < 2 {
                        Self::local_cursor(cursor, bounds, factor)
                    } else {
                        mouse::Cursor::Unavailable
                    };
                    super::dialog::with_opacity(renderer, blend, |renderer| renderer.with_transformation(transform, |renderer| {
                        child.as_widget().draw(&tree.children[index], renderer, theme, style, node, cursor, viewport);
                    }));
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_retargets_from_the_displayed_size_and_settles() {
        let start = Instant::now();
        let mut panel = PanelSize::default();
        let compact = Size::new(260.0, 142.0);
        let expanded = Size::new(408.0, 278.0);
        assert_eq!(panel.observe(compact, start, true), compact);
        assert_eq!(panel.observe(expanded, start, true), compact);

        let reverse = start + Duration::from_millis(75);
        let displayed = panel.size(reverse);
        assert!(displayed.width > compact.width && displayed.width < expanded.width);
        assert!(displayed.height > compact.height && displayed.height < expanded.height);
        assert_eq!(panel.observe(compact, reverse, true), displayed);
        assert_eq!(panel.observe(compact, reverse + RESIZE_TIME, true), compact);
        assert!(panel.changing.is_none());
    }
}
