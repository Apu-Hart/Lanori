//! Scrollables let users navigate an endless amount of content with a scrollbar.
//!
//! # Example
//! ```no_run
//! # mod iced { pub mod widget { pub use iced_widget::*; } }
//! # pub type State = ();
//! # pub type Element<'a, Message> = iced_widget::core::Element<'a, Message, iced_widget::Theme, iced_widget::Renderer>;
//! use iced::widget::{column, scrollable, vertical_space};
//!
//! enum Message {
//!     // ...
//! }
//!
//! fn view(state: &State) -> Element<'_, Message> {
//!     scrollable(column![
//!         "Scroll me!",
//!         vertical_space().height(3000),
//!         "You did it!",
//!     ]).into()
//! }
//! ```
mod local_rail;

use crate::container;
use crate::core::border::{self, Border};
use crate::core::event::{self, Event};
use crate::core::keyboard;
use crate::core::layout;
use crate::core::mouse;
use crate::core::overlay;
use crate::core::renderer;
use crate::core::time::{Duration, Instant};
use crate::core::touch;
use crate::core::widget;
use crate::core::widget::operation::{self, Operation};
use crate::core::widget::tree::{self, Tree};
use crate::core::window;
use crate::core::{
    self, Background, Clipboard, Color, Element, Layout, Length, Padding,
    Pixels, Point, Rectangle, Shell, Size, Theme, Vector, Widget,
};
use crate::runtime::task::{self, Task};
use crate::runtime::Action;

pub use operation::scrollable::{AbsoluteOffset, RelativeOffset};

/// A widget that can vertically display an infinite amount of content with a
/// scrollbar.
///
/// # Example
/// ```no_run
/// # mod iced { pub mod widget { pub use iced_widget::*; } }
/// # pub type State = ();
/// # pub type Element<'a, Message> = iced_widget::core::Element<'a, Message, iced_widget::Theme, iced_widget::Renderer>;
/// use iced::widget::{column, scrollable, vertical_space};
///
/// enum Message {
///     // ...
/// }
///
/// fn view(state: &State) -> Element<'_, Message> {
///     scrollable(column![
///         "Scroll me!",
///         vertical_space().height(3000),
///         "You did it!",
///     ]).into()
/// }
/// ```
#[allow(missing_debug_implementations)]
pub struct Scrollable<
    'a,
    Message,
    Theme = crate::Theme,
    Renderer = crate::Renderer,
> where
    Theme: Catalog,
    Renderer: core::Renderer,
{
    id: Option<Id>,
    width: Length,
    height: Length,
    direction: Direction,
    content: Element<'a, Message, Theme, Renderer>,
    on_scroll: Option<Box<dyn Fn(Viewport) -> Message + 'a>>,
    on_scroll_forward: Option<Box<dyn Fn() -> Message + 'a>>,
    class: Theme::Class<'a>,
    motion: Option<bool>,
    scroll_keys: bool,
    local_vertical_rail: bool,
    content_anchor: Option<ContentAnchor>,
}

impl<'a, Message, Theme, Renderer> Scrollable<'a, Message, Theme, Renderer>
where
    Theme: Catalog,
    Renderer: core::Renderer,
{
    /// Creates a new vertical [`Scrollable`].
    pub fn new(
        content: impl Into<Element<'a, Message, Theme, Renderer>>,
    ) -> Self {
        Self::with_direction(content, Direction::default())
    }

    /// Creates a new vertical [`Scrollable`].
    pub fn with_direction(
        content: impl Into<Element<'a, Message, Theme, Renderer>>,
        direction: impl Into<Direction>,
    ) -> Self {
        Scrollable {
            id: None,
            width: Length::Shrink,
            height: Length::Shrink,
            direction: direction.into(),
            content: content.into(),
            on_scroll: None,
            on_scroll_forward: None,
            class: Theme::default(),
            motion: None,
            scroll_keys: true,
            local_vertical_rail: false,
            content_anchor: None,
        }
        .validate()
    }

    fn validate(mut self) -> Self {
        let size_hint = self.content.as_widget().size_hint();

        debug_assert!(
            self.direction.vertical().is_none() || !size_hint.height.is_fill(),
            "scrollable content must not fill its vertical scrolling axis"
        );

        debug_assert!(
            self.direction.horizontal().is_none() || !size_hint.width.is_fill(),
            "scrollable content must not fill its horizontal scrolling axis"
        );

        if self.direction.horizontal().is_none() {
            self.width = self.width.enclose(size_hint.width);
        }

        if self.direction.vertical().is_none() {
            self.height = self.height.enclose(size_hint.height);
        }

        self
    }

    /// Creates a new [`Scrollable`] with the given [`Direction`].
    pub fn direction(mut self, direction: impl Into<Direction>) -> Self {
        self.direction = direction.into();
        self.validate()
    }

    /// Sets the [`Id`] of the [`Scrollable`].
    pub fn id(mut self, id: Id) -> Self {
        self.id = Some(id);
        self
    }

    /// Sets the width of the [`Scrollable`].
    pub fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    /// Sets the height of the [`Scrollable`].
    pub fn height(mut self, height: impl Into<Length>) -> Self {
        self.height = height.into();
        self
    }

    /// Sets a function to call when the [`Scrollable`] is scrolled.
    ///
    /// The function takes the [`Viewport`] of the [`Scrollable`]
    pub fn on_scroll(mut self, f: impl Fn(Viewport) -> Message + 'a) -> Self {
        self.on_scroll = Some(Box::new(f));
        self
    }

    /// Sets a callback for forward input at the current end of the scroll range.
    pub fn on_scroll_forward(mut self, f: impl Fn() -> Message + 'a) -> Self {
        self.on_scroll_forward = Some(Box::new(f));
        self
    }

    /// Uses a local navigation range for a growing vertical list.
    /// The range follows input and grows around the current scroll position.
    pub fn local_vertical_rail(mut self) -> Self {
        self.local_vertical_rail = true;
        self
    }

    fn notify_scroll_forward(
        &self, position: f32, max: f32, shell: &mut Shell<'_, Message>,
    ) -> bool {
        if position < max {
            return false;
        }
        let Some(callback) = &self.on_scroll_forward else {
            return false;
        };
        shell.publish(callback());
        true
    }

    /// Enables vertical spring scrolling and an activity-based scrollbar.
    /// Disabling animation keeps both inputs and scrollbar feedback immediate.
    pub fn damped_scroll(mut self, animate: bool) -> Self {
        self.motion = Some(animate);
        self
    }

    /// Enables navigation keys while the pointer is over this scroll area.
    pub fn scroll_keys(mut self, enabled: bool) -> Self {
        self.scroll_keys = enabled;
        self
    }

    /// Keeps the absolute viewport position aligned with edits above it.
    ///
    /// The shift is cumulative within a list generation. The saved range is
    /// restored with the offset when the generation changes or the widget remounts.
    pub fn content_anchor(
        mut self, generation: u64, shift: f32, initial_offset: f32,
        initial_vertical_range: Option<(f32, f32)>,
    ) -> Self {
        self.content_anchor = Some(ContentAnchor { generation, shift, initial_offset, initial_vertical_range });
        self
    }

    /// Anchors the vertical [`Scrollable`] direction to the top.
    pub fn anchor_top(self) -> Self {
        self.anchor_y(Anchor::Start)
    }

    /// Anchors the vertical [`Scrollable`] direction to the bottom.
    pub fn anchor_bottom(self) -> Self {
        self.anchor_y(Anchor::End)
    }

    /// Anchors the horizontal [`Scrollable`] direction to the left.
    pub fn anchor_left(self) -> Self {
        self.anchor_x(Anchor::Start)
    }

    /// Anchors the horizontal [`Scrollable`] direction to the right.
    pub fn anchor_right(self) -> Self {
        self.anchor_x(Anchor::End)
    }

    /// Sets the [`Anchor`] of the horizontal direction of the [`Scrollable`], if applicable.
    pub fn anchor_x(mut self, alignment: Anchor) -> Self {
        match &mut self.direction {
            Direction::Horizontal(horizontal)
            | Direction::Both { horizontal, .. } => {
                horizontal.alignment = alignment;
            }
            Direction::Vertical { .. } => {}
        }

        self
    }

    /// Sets the [`Anchor`] of the vertical direction of the [`Scrollable`], if applicable.
    pub fn anchor_y(mut self, alignment: Anchor) -> Self {
        match &mut self.direction {
            Direction::Vertical(vertical)
            | Direction::Both { vertical, .. } => {
                vertical.alignment = alignment;
            }
            Direction::Horizontal { .. } => {}
        }

        self
    }

    /// Embeds the [`Scrollbar`] into the [`Scrollable`], instead of floating on top of the
    /// content.
    ///
    /// The `spacing` provided will be used as space between the [`Scrollbar`] and the contents
    /// of the [`Scrollable`].
    pub fn spacing(mut self, new_spacing: impl Into<Pixels>) -> Self {
        match &mut self.direction {
            Direction::Horizontal(scrollbar)
            | Direction::Vertical(scrollbar) => {
                scrollbar.spacing = Some(new_spacing.into().0);
            }
            Direction::Both { .. } => {}
        }

        self
    }

    /// Sets the style of this [`Scrollable`].
    #[must_use]
    pub fn style(mut self, style: impl Fn(&Theme, Status) -> Style + 'a) -> Self
    where
        Theme::Class<'a>: From<StyleFn<'a, Theme>>,
    {
        self.class = (Box::new(style) as StyleFn<'a, Theme>).into();
        self
    }

    /// Sets the style class of the [`Scrollable`].
    #[cfg(feature = "advanced")]
    #[must_use]
    pub fn class(mut self, class: impl Into<Theme::Class<'a>>) -> Self {
        self.class = class.into();
        self
    }
}

/// The direction of [`Scrollable`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Direction {
    /// Vertical scrolling
    Vertical(Scrollbar),
    /// Horizontal scrolling
    Horizontal(Scrollbar),
    /// Both vertical and horizontal scrolling
    Both {
        /// The properties of the vertical scrollbar.
        vertical: Scrollbar,
        /// The properties of the horizontal scrollbar.
        horizontal: Scrollbar,
    },
}

impl Direction {
    /// Returns the horizontal [`Scrollbar`], if any.
    pub fn horizontal(&self) -> Option<&Scrollbar> {
        match self {
            Self::Horizontal(scrollbar) => Some(scrollbar),
            Self::Both { horizontal, .. } => Some(horizontal),
            Self::Vertical(_) => None,
        }
    }

    /// Returns the vertical [`Scrollbar`], if any.
    pub fn vertical(&self) -> Option<&Scrollbar> {
        match self {
            Self::Vertical(scrollbar) => Some(scrollbar),
            Self::Both { vertical, .. } => Some(vertical),
            Self::Horizontal(_) => None,
        }
    }

    fn align(&self, delta: Vector) -> Vector {
        let horizontal_alignment =
            self.horizontal().map(|p| p.alignment).unwrap_or_default();

        let vertical_alignment =
            self.vertical().map(|p| p.alignment).unwrap_or_default();

        let align = |alignment: Anchor, delta: f32| match alignment {
            Anchor::Start => delta,
            Anchor::End => -delta,
        };

        Vector::new(
            align(horizontal_alignment, delta.x),
            align(vertical_alignment, delta.y),
        )
    }
}

impl Default for Direction {
    fn default() -> Self {
        Self::Vertical(Scrollbar::default())
    }
}

/// A scrollbar within a [`Scrollable`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scrollbar {
    width: f32,
    margin: f32,
    scroller_width: f32,
    alignment: Anchor,
    spacing: Option<f32>,
}

impl Default for Scrollbar {
    fn default() -> Self {
        Self {
            width: 10.0,
            margin: 0.0,
            scroller_width: 10.0,
            alignment: Anchor::Start,
            spacing: None,
        }
    }
}

impl Scrollbar {
    /// Creates new [`Scrollbar`] for use in a [`Scrollable`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the scrollbar width of the [`Scrollbar`] .
    pub fn width(mut self, width: impl Into<Pixels>) -> Self {
        self.width = width.into().0.max(0.0);
        self
    }

    /// Sets the scrollbar margin of the [`Scrollbar`] .
    pub fn margin(mut self, margin: impl Into<Pixels>) -> Self {
        self.margin = margin.into().0;
        self
    }

    /// Sets the scroller width of the [`Scrollbar`] .
    pub fn scroller_width(mut self, scroller_width: impl Into<Pixels>) -> Self {
        self.scroller_width = scroller_width.into().0.max(0.0);
        self
    }

    /// Sets the [`Anchor`] of the [`Scrollbar`] .
    pub fn anchor(mut self, alignment: Anchor) -> Self {
        self.alignment = alignment;
        self
    }

    /// Sets whether the [`Scrollbar`] should be embedded in the [`Scrollable`], using
    /// the given spacing between itself and the contents.
    ///
    /// An embedded [`Scrollbar`] will always be displayed, will take layout space,
    /// and will not float over the contents.
    pub fn spacing(mut self, spacing: impl Into<Pixels>) -> Self {
        self.spacing = Some(spacing.into().0);
        self
    }
}

/// The anchor of the scroller of the [`Scrollable`] relative to its [`Viewport`]
/// on a given axis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Anchor {
    /// Scroller is anchoer to the start of the [`Viewport`].
    #[default]
    Start,
    /// Content is aligned to the end of the [`Viewport`].
    End,
}

impl<'a, Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for Scrollable<'a, Message, Theme, Renderer>
where
    Theme: Catalog,
    Renderer: core::Renderer,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::new())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: self.width,
            height: self.height,
        }
    }

    fn layout(
        &self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let (right_padding, bottom_padding) = match self.direction {
            Direction::Vertical(Scrollbar {
                width,
                margin,
                spacing: Some(spacing),
                ..
            }) => (width + margin * 2.0 + spacing, 0.0),
            Direction::Horizontal(Scrollbar {
                width,
                margin,
                spacing: Some(spacing),
                ..
            }) => (0.0, width + margin * 2.0 + spacing),
            _ => (0.0, 0.0),
        };

        let node = layout::padded(
            limits,
            self.width,
            self.height,
            Padding {
                right: right_padding,
                bottom: bottom_padding,
                ..Padding::ZERO
            },
            |limits| {
                let child_limits = layout::Limits::new(
                    Size::new(limits.min().width, limits.min().height),
                    Size::new(
                        if self.direction.horizontal().is_some() {
                            f32::INFINITY
                        } else {
                            limits.max().width
                        },
                        if self.direction.vertical().is_some() {
                            f32::MAX
                        } else {
                            limits.max().height
                        },
                    ),
                );

                self.content.as_widget().layout(
                    &mut tree.children[0],
                    renderer,
                    &child_limits,
                )
            },
        );
        if self.motion.is_some() {
            let max = (node.children()[0].bounds().height - node.bounds().height).max(0.0);
            let state = tree.state.downcast_mut::<State>();
            if self.local_vertical_rail {
                let _ = state.local_rail.get_or_insert_with(Default::default);
            } else {
                state.local_rail = None;
            }
            state.reconcile(self.content_anchor, max);
            state.update_local_rail(node.bounds().height, max);
        }
        node
    }

    fn operate(
        &self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<State>();

        let bounds = layout.bounds();
        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();
        let translation =
            state.translation(self.direction, bounds, content_bounds);

        operation.scrollable(
            state,
            self.id.as_ref().map(|id| &id.0),
            bounds,
            content_bounds,
            translation,
        );

        operation.container(
            self.id.as_ref().map(|id| &id.0),
            bounds,
            &mut |operation| {
                self.content.as_widget().operate(
                    &mut tree.children[0],
                    layout.children().next().unwrap(),
                    renderer,
                    operation,
                );
            },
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
    ) -> event::Status {
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        let input_bounds = if self.motion.is_some() {
            bounds.intersection(viewport)
        } else {
            Some(bounds)
        };
        let cursor_over_scrollable = input_bounds.and_then(|area| cursor.position_over(area));

        let content = layout.children().next().unwrap();
        let content_bounds = content.bounds();

        let max_y = (content_bounds.height - bounds.height).max(0.0);
        if let Some(animate) = self.motion {
            match event {
                Event::Window(window::Event::RedrawRequested(now)) => {
                    if !animate {
                        state.finish_spring();
                    } else if state.advance_spring(now) {
                        state.vertical_feedback.activity = Some(now);
                        redraw_scroll(shell, now);
                    }
                    let offset = state.offset_y.absolute(0.0, max_y);
                    if let Some(rail) = &mut state.local_rail {
                        if rail.advance(offset, bounds.height, max_y, animate, now) {
                            redraw_scroll(shell, now);
                        }
                    }
                }
                Event::Window(window::Event::Unfocused) => {
                    state.spring = None;
                    state.navigation_focused = false;
                    state.release_local_drag(max_y);
                    state.y_scroller_grabbed_at = None;
                }
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                | Event::Touch(touch::Event::FingerPressed { .. }) => {
                    state.navigation_focused = cursor_over_scrollable.is_some();
                    if state.navigation_focused {
                        state.spring = None;
                    }
                }
                _ => {}
            }
        }

        let scrollbars =
            Scrollbars::new(state, self.direction, bounds, content_bounds);

        let (mouse_over_y_scrollbar, mouse_over_x_scrollbar) =
            scrollbars.is_mouse_over(cursor);

        if let Some(animate) = self.motion {
            if let Event::Window(window::Event::RedrawRequested(now)) = event {
                let has_thumb = scrollbars.y.is_some_and(|bar| bar.scroller.is_some());
                state.vertical_feedback.update(
                    has_thumb,
                    mouse_over_y_scrollbar || state.y_scroller_grabbed_at.is_some(),
                    animate,
                    now,
                    shell,
                );
            } else if matches!(event, Event::Mouse(_) | Event::Touch(_)) {
                shell.request_redraw(window::RedrawRequest::NextFrame);
            }
        }

        if let Some(last_scrolled) = state.last_scrolled {
            let clear_transaction = match event {
                Event::Mouse(
                    mouse::Event::ButtonPressed(_)
                    | mouse::Event::ButtonReleased(_)
                    | mouse::Event::CursorLeft,
                ) => true,
                Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                    last_scrolled.elapsed() > Duration::from_millis(100)
                }
                _ => last_scrolled.elapsed() > Duration::from_millis(1500),
            };

            if clear_transaction {
                state.last_scrolled = None;
            }
        }

        if let Some(scroller_grabbed_at) = state.y_scroller_grabbed_at {
            match event {
                Event::Mouse(mouse::Event::CursorMoved { .. })
                | Event::Touch(touch::Event::FingerMoved { .. }) => {
                    if let Some(scrollbar) = scrollbars.y {
                        let Some(cursor_position) = cursor.position() else {
                            return event::Status::Ignored;
                        };

                        let percentage = scrollbar.scroll_percentage_y(
                            scroller_grabbed_at, cursor_position,
                        );
                        let was_at_end = state.offset_y.absolute(0.0, max_y) >= max_y;
                        let local_drag = state.local_rail.and_then(local_rail::Rail::grabbed);
                        if let Some(range) = local_drag {
                            let offset = range.position(percentage, max_y);
                            state.scroll_y_to_absolute(offset);
                        } else {
                            state.scroll_y_to(percentage, bounds, content_bounds);
                        }
                        if was_at_end && cursor_position.y > scrollbar.bounds.y + scrollbar.bounds.height
                            && percentage > 1.0 && self.notify_scroll_forward(max_y, max_y, shell)
                            && local_drag.is_none()
                        {
                            state.y_scroller_grabbed_at = None;
                        }

                        let _ = notify_scroll(
                            state,
                            &self.on_scroll,
                            self.direction,
                            bounds,
                            content_bounds,
                            shell,
                        );

                        return event::Status::Captured;
                    }
                }
                _ => {}
            }
        } else if mouse_over_y_scrollbar {
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Left,
                ))
                | Event::Touch(touch::Event::FingerPressed { .. }) => {
                    let Some(cursor_position) = cursor.position() else {
                        return event::Status::Ignored;
                    };

                    if let (Some(scroller_grabbed_at), Some(scrollbar)) = (
                        scrollbars.grab_y_scroller(cursor_position),
                        scrollbars.y,
                    ) {
                        let percentage = scrollbar.scroll_percentage_y(scroller_grabbed_at, cursor_position);
                        let offset = state.offset_y.absolute(0.0, max_y);
                        if let Some(rail) = &mut state.local_rail {
                            let range = rail.grab(offset, max_y);
                            state.scroll_y_to_absolute(range.position(percentage, max_y));
                        } else {
                            state.scroll_y_to(percentage, bounds, content_bounds);
                        }

                        state.y_scroller_grabbed_at = Some(scroller_grabbed_at);

                        let _ = notify_scroll(
                            state,
                            &self.on_scroll,
                            self.direction,
                            bounds,
                            content_bounds,
                            shell,
                        );
                    }

                    return event::Status::Captured;
                }
                _ => {}
            }
        }

        if let Some(scroller_grabbed_at) = state.x_scroller_grabbed_at {
            match event {
                Event::Mouse(mouse::Event::CursorMoved { .. })
                | Event::Touch(touch::Event::FingerMoved { .. }) => {
                    let Some(cursor_position) = cursor.position() else {
                        return event::Status::Ignored;
                    };

                    if let Some(scrollbar) = scrollbars.x {
                        state.scroll_x_to(
                            scrollbar.scroll_percentage_x(
                                scroller_grabbed_at,
                                cursor_position,
                            ),
                            bounds,
                            content_bounds,
                        );

                        let _ = notify_scroll(
                            state,
                            &self.on_scroll,
                            self.direction,
                            bounds,
                            content_bounds,
                            shell,
                        );
                    }

                    return event::Status::Captured;
                }
                _ => {}
            }
        } else if mouse_over_x_scrollbar {
            match event {
                Event::Mouse(mouse::Event::ButtonPressed(
                    mouse::Button::Left,
                ))
                | Event::Touch(touch::Event::FingerPressed { .. }) => {
                    let Some(cursor_position) = cursor.position() else {
                        return event::Status::Ignored;
                    };

                    if let (Some(scroller_grabbed_at), Some(scrollbar)) = (
                        scrollbars.grab_x_scroller(cursor_position),
                        scrollbars.x,
                    ) {
                        state.scroll_x_to(
                            scrollbar.scroll_percentage_x(
                                scroller_grabbed_at,
                                cursor_position,
                            ),
                            bounds,
                            content_bounds,
                        );

                        state.x_scroller_grabbed_at = Some(scroller_grabbed_at);

                        let _ = notify_scroll(
                            state,
                            &self.on_scroll,
                            self.direction,
                            bounds,
                            content_bounds,
                            shell,
                        );

                        return event::Status::Captured;
                    }
                }
                _ => {}
            }
        }

        let content_status = if state.last_scrolled.is_some()
            && matches!(event, Event::Mouse(mouse::Event::WheelScrolled { .. }))
        {
            event::Status::Ignored
        } else {
            let cursor = match cursor_over_scrollable {
                Some(cursor_position)
                    if !(mouse_over_x_scrollbar || mouse_over_y_scrollbar) =>
                {
                    mouse::Cursor::Available(
                        cursor_position
                            + state.translation(
                                self.direction,
                                bounds,
                                content_bounds,
                            ),
                    )
                }
                _ => mouse::Cursor::Unavailable,
            };

            let translation =
                state.translation(self.direction, bounds, content_bounds);

            let redraw = matches!(event, Event::Window(window::Event::RedrawRequested(_)));
            let prior_ime = redraw.then(|| shell.take_input_method()).flatten();
            let status = self.content.as_widget_mut().on_event(
                &mut tree.children[0],
                event.clone(),
                content,
                cursor,
                renderer,
                clipboard,
                shell,
                &Rectangle {
                    y: bounds.y + translation.y,
                    x: bounds.x + translation.x,
                    ..bounds
                },
            );
            if redraw {
                let request = shell.take_input_method().and_then(|mut request| {
                    request.caret = request.caret - translation;
                    bounds.intersection(&request.caret).map(|_| request)
                });
                if let Some(request) = prior_ime.or(request) {
                    shell.request_input_method(request);
                }
            }
            status
        };

        if matches!(
            event,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                | Event::Touch(
                    touch::Event::FingerLifted { .. }
                        | touch::Event::FingerLost { .. }
                )
        ) {
            state.scroll_area_touched_at = None;
            state.x_scroller_grabbed_at = None;
            state.y_scroller_grabbed_at = None;
            state.release_local_drag(max_y);

            return content_status;
        }

        if let event::Status::Captured = content_status {
            return event::Status::Captured;
        }

        if let Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) =
            event
        {
            state.keyboard_modifiers = modifiers;

            return event::Status::Ignored;
        }

        match event {
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                if self.local_vertical_rail && state.y_scroller_grabbed_at.is_some() {
                    return event::Status::Captured;
                }
                if cursor_over_scrollable.is_none() {
                    return event::Status::Ignored;
                }

                if let (Some(true), mouse::ScrollDelta::Lines { x, y }) = (self.motion, delta) {
                    let lines = if cfg!(target_os = "macos") && state.keyboard_modifiers.shift() { x } else { y };
                    let now = Instant::now();
                    let moving = state.drive_spring(ScrollTarget::By(-lines * 60.0), max_y, now);
                    let position = state.spring.map_or(state.offset_y.absolute(0.0, max_y), |spring| spring.target);
                    let extended = lines < 0.0 && state.y_scroller_grabbed_at.is_none()
                        && self.notify_scroll_forward(position, max_y, shell);
                    if moving || extended {
                        state.vertical_feedback.activity = Some(Instant::now());
                        state.last_scrolled = Some(Instant::now());
                        shell.request_redraw(window::RedrawRequest::NextFrame);
                        return event::Status::Captured;
                    }
                    return event::Status::Ignored;
                }
                if self.motion.is_some() {
                    state.spring = None;
                    state.vertical_feedback.activity = Some(Instant::now());
                }

                let delta = match delta {
                    mouse::ScrollDelta::Lines { x, y } => {
                        let is_shift_pressed = state.keyboard_modifiers.shift();

                        // macOS automatically inverts the axes when Shift is pressed
                        let (x, y) =
                            if cfg!(target_os = "macos") && is_shift_pressed {
                                (y, x)
                            } else {
                                (x, y)
                            };

                        let is_vertical = match self.direction {
                            Direction::Vertical(_) => true,
                            Direction::Horizontal(_) => false,
                            Direction::Both { .. } => !is_shift_pressed,
                        };

                        let movement = if is_vertical {
                            Vector::new(x, y)
                        } else {
                            Vector::new(y, x)
                        };

                        // TODO: Configurable speed/friction (?)
                        -movement * 60.0
                    }
                    mouse::ScrollDelta::Pixels { x, y } => -Vector::new(x, y),
                };

                let delta = self.direction.align(delta);
                state.scroll(delta, bounds, content_bounds);

                let has_scrolled = notify_scroll(
                    state,
                    &self.on_scroll,
                    self.direction,
                    bounds,
                    content_bounds,
                    shell,
                );

                let extended = delta.y > 0.0 && state.y_scroller_grabbed_at.is_none()
                    && self.notify_scroll_forward(
                        state.offset_y.absolute(0.0, max_y), max_y, shell,
                    );
                let in_transaction = state.last_scrolled.is_some();

                if has_scrolled || in_transaction || extended {
                    event::Status::Captured
                } else {
                    event::Status::Ignored
                }
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key), modifiers, ..
            }) if self.motion.is_some() && self.scroll_keys && input_bounds.is_some()
                && (!self.local_vertical_rail || state.y_scroller_grabbed_at.is_none())
                && (state.navigation_focused || cursor_over_scrollable.is_some())
                && !modifiers.control() && !modifiers.alt() && !modifiers.logo()
                && (max_y > 0.0 || self.on_scroll_forward.is_some()) =>
            {
                use keyboard::key::Named;
                let target = match key {
                    Named::PageUp => ScrollTarget::By(-bounds.height * 0.9),
                    Named::PageDown => ScrollTarget::By(bounds.height * 0.9),
                    Named::Home => ScrollTarget::To(0.0),
                    Named::End => ScrollTarget::To(max_y),
                    _ => return event::Status::Ignored,
                };
                let now = Instant::now();
                if self.motion == Some(true) {
                    let _ = state.drive_spring(target, max_y, now);
                } else {
                    state.spring = None;
                    let position = target.resolve(state.offset_y.absolute(0.0, max_y));
                    state.offset_y = Offset::Absolute(position.clamp(0.0, max_y));
                    let _ = notify_scroll(state, &self.on_scroll, self.direction, bounds, content_bounds, shell);
                }
                if matches!(key, Named::PageDown | Named::End) && state.y_scroller_grabbed_at.is_none() {
                    let position = state.spring.map_or(state.offset_y.absolute(0.0, max_y), |spring| spring.target);
                    let _ = self.notify_scroll_forward(position, max_y, shell);
                }
                state.vertical_feedback.activity = Some(now);
                shell.request_redraw(window::RedrawRequest::NextFrame);
                event::Status::Captured
            }
            Event::Touch(event)
                if state.scroll_area_touched_at.is_some()
                    || !mouse_over_y_scrollbar && !mouse_over_x_scrollbar
                        && (self.motion.is_none() || (max_y > 0.0 && cursor_over_scrollable.is_some())) =>
            {
                match event {
                    touch::Event::FingerPressed { .. } => {
                        let Some(cursor_position) = cursor.position() else {
                            return event::Status::Ignored;
                        };

                        state.scroll_area_touched_at = Some(cursor_position);
                    }
                    touch::Event::FingerMoved { .. } => {
                        if let Some(scroll_box_touched_at) =
                            state.scroll_area_touched_at
                        {
                            let Some(cursor_position) = cursor.position()
                            else {
                                return event::Status::Ignored;
                            };

                            let delta = Vector::new(
                                scroll_box_touched_at.x - cursor_position.x,
                                scroll_box_touched_at.y - cursor_position.y,
                            );

                            state.scroll(
                                self.direction.align(delta),
                                bounds,
                                content_bounds,
                            );

                            state.scroll_area_touched_at =
                                Some(cursor_position);
                            state.vertical_feedback.activity = Some(Instant::now());

                            // TODO: bubble up touch movements if not consumed.
                            let _ = notify_scroll(
                                state,
                                &self.on_scroll,
                                self.direction,
                                bounds,
                                content_bounds,
                                shell,
                            );
                            if delta.y > 0.0 {
                                let _ = self.notify_scroll_forward(
                                    state.offset_y.absolute(0.0, max_y), max_y, shell,
                                );
                            }
                        }
                    }
                    _ => {}
                }

                event::Status::Captured
            }
            Event::Window(window::Event::RedrawRequested(_)) => {
                if self.motion.is_none() && bounds.width >= content_bounds.width
                    && bounds.height >= content_bounds.height
                {
                    return event::Status::Ignored;
                }
                let _ = notify_viewport(
                    state,
                    &self.on_scroll,
                    self.direction,
                    bounds,
                    content_bounds,
                    shell,
                );

                event::Status::Ignored
            }
            _ => event::Status::Ignored,
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();

        let bounds = layout.bounds();
        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();

        let Some(visible_bounds) = bounds.intersection(viewport) else {
            return;
        };

        let scrollbars =
            Scrollbars::new(state, self.direction, bounds, content_bounds);

        let cursor_over_scrollable = cursor.position_over(bounds);
        let (mouse_over_y_scrollbar, mouse_over_x_scrollbar) =
            scrollbars.is_mouse_over(cursor);

        let translation =
            state.translation(self.direction, bounds, content_bounds);

        let cursor = match cursor_over_scrollable {
            Some(cursor_position)
                if !(mouse_over_x_scrollbar || mouse_over_y_scrollbar) =>
            {
                mouse::Cursor::Available(cursor_position + translation)
            }
            _ => mouse::Cursor::Unavailable,
        };

        let status = if state.y_scroller_grabbed_at.is_some()
            || state.x_scroller_grabbed_at.is_some()
        {
            Status::Dragged {
                is_horizontal_scrollbar_dragged: state
                    .x_scroller_grabbed_at
                    .is_some(),
                is_vertical_scrollbar_dragged: state
                    .y_scroller_grabbed_at
                    .is_some(),
            }
        } else if cursor_over_scrollable.is_some() {
            Status::Hovered {
                is_horizontal_scrollbar_hovered: mouse_over_x_scrollbar,
                is_vertical_scrollbar_hovered: mouse_over_y_scrollbar,
            }
        } else {
            Status::Active
        };

        let style = theme.style(&self.class, status);

        container::draw_background(renderer, &style.container, layout.bounds());

        // Draw inner content
        if scrollbars.active() {
            renderer.with_layer(visible_bounds, |renderer| {
                renderer.with_translation(
                    Vector::new(-translation.x, -translation.y),
                    |renderer| {
                        self.content.as_widget().draw(
                            &tree.children[0],
                            renderer,
                            theme,
                            defaults,
                            content_layout,
                            cursor,
                            &Rectangle {
                                y: bounds.y + translation.y,
                                x: bounds.x + translation.x,
                                ..bounds
                            },
                        );
                    },
                );
            });

            let draw_scrollbar =
                |renderer: &mut Renderer,
                 style: Rail,
                 scrollbar: &internals::Scrollbar| {
                    if scrollbar.bounds.width > 0.0
                        && scrollbar.bounds.height > 0.0
                        && (style.background.is_some()
                            || (style.border.color != Color::TRANSPARENT
                                && style.border.width > 0.0))
                    {
                        renderer.fill_quad(
                            renderer::Quad {
                                bounds: scrollbar.bounds,
                                border: style.border,
                                ..renderer::Quad::default()
                            },
                            style.background.unwrap_or(Background::Color(
                                Color::TRANSPARENT,
                            )),
                        );
                    }

                    if let Some(scroller) = scrollbar.scroller {
                        if scroller.bounds.width > 0.0
                            && scroller.bounds.height > 0.0
                            && (style.scroller.color != Color::TRANSPARENT
                                || (style.scroller.border.color
                                    != Color::TRANSPARENT
                                    && style.scroller.border.width > 0.0))
                        {
                            renderer.fill_quad(
                                renderer::Quad {
                                    bounds: scroller.bounds,
                                    border: style.scroller.border,
                                    ..renderer::Quad::default()
                                },
                                style.scroller.color,
                            );
                        }
                    }
                };

            renderer.with_layer(
                Rectangle {
                    width: (visible_bounds.width + 2.0).min(viewport.width),
                    height: (visible_bounds.height + 2.0).min(viewport.height),
                    ..visible_bounds
                },
                |renderer| {
                    if let Some(scrollbar) = scrollbars.y {
                        let mut rail = style.vertical_rail;
                        if self.motion.is_some() {
                            rail.scroller.color.a *= if state.y_scroller_grabbed_at.is_some() {
                                1.0
                            } else {
                                state.vertical_feedback.opacity
                            };
                            rail.background = None;
                        }
                        draw_scrollbar(renderer, rail, &scrollbar);
                    }

                    if let Some(scrollbar) = scrollbars.x {
                        draw_scrollbar(
                            renderer,
                            style.horizontal_rail,
                            &scrollbar,
                        );
                    }

                    if let (Some(x), Some(y)) = (scrollbars.x, scrollbars.y) {
                        let background =
                            style.gap.or(style.container.background);

                        if let Some(background) = background {
                            renderer.fill_quad(
                                renderer::Quad {
                                    bounds: Rectangle {
                                        x: y.bounds.x,
                                        y: x.bounds.y,
                                        width: y.bounds.width,
                                        height: x.bounds.height,
                                    },
                                    ..renderer::Quad::default()
                                },
                                background,
                            );
                        }
                    }
                },
            );
        } else {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                defaults,
                content_layout,
                cursor,
                &Rectangle {
                    x: bounds.x + translation.x,
                    y: bounds.y + translation.y,
                    ..bounds
                },
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let cursor_over_scrollable = cursor.position_over(bounds);

        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();

        let scrollbars =
            Scrollbars::new(state, self.direction, bounds, content_bounds);

        let (mouse_over_y_scrollbar, mouse_over_x_scrollbar) =
            scrollbars.is_mouse_over(cursor);

        if (mouse_over_x_scrollbar || mouse_over_y_scrollbar)
            || state.scrollers_grabbed()
        {
            mouse::Interaction::None
        } else {
            let translation =
                state.translation(self.direction, bounds, content_bounds);

            let cursor = match cursor_over_scrollable {
                Some(cursor_position)
                    if !(mouse_over_x_scrollbar || mouse_over_y_scrollbar) =>
                {
                    mouse::Cursor::Available(cursor_position + translation)
                }
                _ => mouse::Cursor::Unavailable,
            };

            self.content.as_widget().mouse_interaction(
                &tree.children[0],
                content_layout,
                cursor,
                &Rectangle {
                    y: bounds.y + translation.y,
                    x: bounds.x + translation.x,
                    ..bounds
                },
                renderer,
            )
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        let bounds = layout.bounds();
        let content_layout = layout.children().next().unwrap();
        let content_bounds = content_layout.bounds();

        let offset = tree.state.downcast_ref::<State>().translation(
            self.direction,
            bounds,
            content_bounds,
        );

        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout.children().next().unwrap(),
            renderer,
            translation - offset,
        )
    }
}

impl<'a, Message, Theme, Renderer>
    From<Scrollable<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a + Catalog,
    Renderer: 'a + core::Renderer,
{
    fn from(
        text_input: Scrollable<'a, Message, Theme, Renderer>,
    ) -> Element<'a, Message, Theme, Renderer> {
        Element::new(text_input)
    }
}

/// The identifier of a [`Scrollable`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Id(widget::Id);

impl Id {
    /// Creates a custom [`Id`].
    pub fn new(id: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        Self(widget::Id::new(id))
    }

    /// Creates a unique [`Id`].
    ///
    /// This function produces a different [`Id`] every time it is called.
    pub fn unique() -> Self {
        Self(widget::Id::unique())
    }
}

impl From<Id> for widget::Id {
    fn from(id: Id) -> Self {
        id.0
    }
}

/// Produces a [`Task`] that snaps the [`Scrollable`] with the given [`Id`]
/// to the provided [`RelativeOffset`].
pub fn snap_to<T>(id: Id, offset: RelativeOffset) -> Task<T> {
    task::effect(Action::widget(operation::scrollable::snap_to(id.0, offset)))
}

/// Produces a [`Task`] that scrolls the [`Scrollable`] with the given [`Id`]
/// to the provided [`AbsoluteOffset`].
pub fn scroll_to<T>(id: Id, offset: AbsoluteOffset) -> Task<T> {
    task::effect(Action::widget(operation::scrollable::scroll_to(
        id.0, offset,
    )))
}

/// Produces a [`Task`] that scrolls the [`Scrollable`] with the given [`Id`]
/// by the provided [`AbsoluteOffset`].
pub fn scroll_by<T>(id: Id, offset: AbsoluteOffset) -> Task<T> {
    task::effect(Action::widget(operation::scrollable::scroll_by(
        id.0, offset,
    )))
}

fn notify_scroll<Message>(
    state: &mut State,
    on_scroll: &Option<Box<dyn Fn(Viewport) -> Message + '_>>,
    direction: Direction,
    bounds: Rectangle,
    content_bounds: Rectangle,
    shell: &mut Shell<'_, Message>,
) -> bool {
    if bounds.width >= content_bounds.width && bounds.height >= content_bounds.height {
        return false;
    }
    if notify_viewport(state, on_scroll, direction, bounds, content_bounds, shell) {
        state.last_scrolled = Some(Instant::now());

        true
    } else {
        false
    }
}

fn notify_viewport<Message>(
    state: &mut State,
    on_scroll: &Option<Box<dyn Fn(Viewport) -> Message + '_>>,
    direction: Direction,
    bounds: Rectangle,
    content_bounds: Rectangle,
    shell: &mut Shell<'_, Message>,
) -> bool {
    let max = (content_bounds.height - bounds.height).max(0.0);
    state.update_local_rail(bounds.height, max);
    let mut viewport = Viewport {
        offset_x: state.offset_x,
        offset_y: state.offset_y,
        spring: state.spring,
        vertical_thumb: None,
        vertical_range: state.local_range(state.offset_y.absolute(0.0, max), max)
            .map(local_rail::Range::limits),
        vertical_dragging: state.y_scroller_grabbed_at.is_some(),
        bounds,
        content_bounds,
    };

    // Don't publish redundant viewports to shell
    if let Some(last_notified) = state.last_notified {
        let last_relative_offset = last_notified.relative_offset();
        let current_relative_offset = viewport.relative_offset();

        let last_absolute_offset = last_notified.absolute_offset();
        let current_absolute_offset = viewport.absolute_offset();

        let unchanged = |a: f32, b: f32| {
            (a - b).abs() <= f32::EPSILON || (a.is_nan() && b.is_nan())
        };

        if last_notified.bounds == bounds
            && last_notified.content_bounds == content_bounds
            && last_notified.vertical_dragging == viewport.vertical_dragging
            && last_notified.vertical_range == viewport.vertical_range
            && unchanged(last_relative_offset.x, current_relative_offset.x)
            && unchanged(last_relative_offset.y, current_relative_offset.y)
            && unchanged(last_absolute_offset.x, current_absolute_offset.x)
            && unchanged(last_absolute_offset.y, current_absolute_offset.y)
        {
            return false;
        }
    }

    state.last_notified = Some(viewport);

    if let Some(on_scroll) = on_scroll {
        viewport.vertical_thumb = Scrollbars::new(state, direction, bounds, content_bounds)
            .y.and_then(|bar| bar.scroller).map(|thumb| thumb.bounds);
        shell.publish(on_scroll(viewport));
    }

    true
}

const SPRING_RATE: f32 = 28.0;

fn redraw_scroll<Message>(shell: &mut Shell<'_, Message>, now: Instant) {
    shell.request_redraw(window::RedrawRequest::At(now + Duration::from_millis(16)));
}

#[derive(Debug, Clone, Copy)]
struct ContentAnchor {
    generation: u64,
    shift: f32,
    initial_offset: f32,
    initial_vertical_range: Option<(f32, f32)>,
}

#[derive(Clone, Copy)]
enum ScrollTarget {
    By(f32),
    To(f32),
}

impl ScrollTarget {
    fn resolve(self, from: f32) -> f32 {
        match self {
            Self::By(delta) => from + delta,
            Self::To(position) => position,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ScrollSpring {
    target: f32,
    velocity: f32,
    frame: Instant,
}

#[derive(Debug, Clone, Copy, Default)]
struct ScrollbarFeedback {
    activity: Option<Instant>,
    frame: Option<Instant>,
    opacity: f32,
}

impl ScrollbarFeedback {
    fn update<Message>(
        &mut self, has_thumb: bool, direct: bool,
        animate: bool, now: Instant, shell: &mut Shell<'_, Message>,
    ) {
        if !has_thumb {
            *self = Self::default();
            return;
        }
        let idle_since = self.activity.map(|at| at + Duration::from_millis(850));
        let recent = idle_since.is_some_and(|until| now < until);
        let target = if direct || recent { 1.0 } else { 0.0 };
        let dt = self.frame.replace(now).map_or(0.016, |frame|
            now.saturating_duration_since(frame).as_secs_f32().min(0.05));
        let step = dt / if target > self.opacity { 0.12 } else { 0.18 };
        self.opacity = if animate {
            self.opacity + (target - self.opacity).clamp(-step, step)
        } else { target };
        if (target - self.opacity).abs() > 0.001 {
            redraw_scroll(shell, now);
        } else if let Some(until) = idle_since.filter(|_| recent && !direct) {
            shell.request_redraw(window::RedrawRequest::At(until));
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct State {
    scroll_area_touched_at: Option<Point>,
    offset_y: Offset,
    y_scroller_grabbed_at: Option<f32>,
    offset_x: Offset,
    x_scroller_grabbed_at: Option<f32>,
    keyboard_modifiers: keyboard::Modifiers,
    last_notified: Option<Viewport>,
    last_scrolled: Option<Instant>,
    spring: Option<ScrollSpring>,
    navigation_focused: bool,
    content_anchor: Option<ContentAnchor>,
    vertical_feedback: ScrollbarFeedback,
    local_rail: Option<local_rail::Rail>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            scroll_area_touched_at: None,
            offset_y: Offset::Absolute(0.0),
            y_scroller_grabbed_at: None,
            offset_x: Offset::Absolute(0.0),
            x_scroller_grabbed_at: None,
            keyboard_modifiers: keyboard::Modifiers::default(),
            last_notified: None,
            last_scrolled: None,
            spring: None,
            navigation_focused: false,
            content_anchor: None,
            vertical_feedback: ScrollbarFeedback::default(),
            local_rail: None,
        }
    }
}

impl operation::Scrollable for State {
    fn snap_to(&mut self, offset: RelativeOffset) {
        State::snap_to(self, offset);
    }

    fn scroll_to(&mut self, offset: AbsoluteOffset) {
        State::scroll_to(self, offset);
    }

    fn scroll_by(
        &mut self,
        offset: AbsoluteOffset,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        State::scroll_by(self, offset, bounds, content_bounds);
    }
}

#[derive(Debug, Clone, Copy)]
enum Offset {
    Absolute(f32),
    Relative(f32),
}

impl Offset {
    fn absolute(self, viewport: f32, content: f32) -> f32 {
        match self {
            Offset::Absolute(absolute) => {
                absolute.min((content - viewport).max(0.0))
            }
            Offset::Relative(percentage) => {
                ((content - viewport) * percentage).max(0.0)
            }
        }
    }

    fn translation(
        self,
        viewport: f32,
        content: f32,
        alignment: Anchor,
    ) -> f32 {
        let offset = self.absolute(viewport, content);

        match alignment {
            Anchor::Start => offset,
            Anchor::End => ((content - viewport).max(0.0) - offset).max(0.0),
        }
    }
}

/// The current [`Viewport`] of the [`Scrollable`].
#[derive(Debug, Clone, Copy)]
pub struct Viewport {
    offset_x: Offset,
    offset_y: Offset,
    spring: Option<ScrollSpring>,
    vertical_thumb: Option<Rectangle>,
    vertical_range: Option<(f32, f32)>,
    vertical_dragging: bool,
    bounds: Rectangle,
    content_bounds: Rectangle,
}

impl Viewport {
    /// Returns the [`AbsoluteOffset`] of the current [`Viewport`].
    pub fn absolute_offset(&self) -> AbsoluteOffset {
        let x = self
            .offset_x
            .absolute(self.bounds.width, self.content_bounds.width);
        let y = self
            .offset_y
            .absolute(self.bounds.height, self.content_bounds.height);

        AbsoluteOffset { x, y }
    }

    /// Returns the [`AbsoluteOffset`] of the current [`Viewport`], but with its
    /// alignment reversed.
    ///
    /// This method can be useful to switch the alignment of a [`Scrollable`]
    /// while maintaining its scrolling position.
    pub fn absolute_offset_reversed(&self) -> AbsoluteOffset {
        let AbsoluteOffset { x, y } = self.absolute_offset();

        AbsoluteOffset {
            x: (self.content_bounds.width - self.bounds.width).max(0.0) - x,
            y: (self.content_bounds.height - self.bounds.height).max(0.0) - y,
        }
    }

    /// Returns the [`RelativeOffset`] of the current [`Viewport`].
    pub fn relative_offset(&self) -> RelativeOffset {
        let AbsoluteOffset { x, y } = self.absolute_offset();

        let x = x / (self.content_bounds.width - self.bounds.width);
        let y = y / (self.content_bounds.height - self.bounds.height);

        RelativeOffset { x, y }
    }

    /// Returns the vertical spring target and velocity in logical pixels.
    pub fn vertical_motion(&self) -> (f32, f32) {
        self.spring.map_or_else(
            || (self.absolute_offset().y, 0.0),
            |spring| (spring.target, spring.velocity),
        )
    }

    /// Returns the vertical scrollbar thumb geometry in logical pixels.
    pub fn vertical_thumb(&self) -> Option<Rectangle> {
        self.vertical_thumb
    }

    /// Returns the local vertical navigation range, when enabled.
    pub fn vertical_navigation_range(&self) -> Option<(f32, f32)> {
        self.vertical_range
    }

    /// Returns whether the vertical scrollbar thumb is grabbed.
    pub fn vertical_dragging(&self) -> bool {
        self.vertical_dragging
    }

    /// Returns the bounds of the current [`Viewport`].
    pub fn bounds(&self) -> Rectangle {
        self.bounds
    }

    /// Returns the content bounds of the current [`Viewport`].
    pub fn content_bounds(&self) -> Rectangle {
        self.content_bounds
    }
}

impl State {
    /// Creates a new [`State`] with the scrollbar(s) at the beginning.
    pub fn new() -> Self {
        State::default()
    }

    fn reconcile(&mut self, anchor: Option<ContentAnchor>, max: f32) {
        let mut current = match self.offset_y {
            Offset::Absolute(offset) => offset,
            Offset::Relative(ratio) => ratio * max,
        };
        if let Some(anchor) = anchor {
            match self.content_anchor {
                Some(previous) if previous.generation == anchor.generation => {
                    let shift = anchor.shift - previous.shift;
                    current += shift;
                    if let Some(rail) = &mut self.local_rail {
                        rail.shift(shift);
                    }
                    if let Some(spring) = &mut self.spring {
                        spring.target += shift;
                    }
                }
                _ => {
                    current = anchor.initial_offset;
                    self.spring = None;
                    self.vertical_feedback = ScrollbarFeedback::default();
                    if let Some(rail) = &mut self.local_rail {
                        *rail = anchor.initial_vertical_range
                            .map_or_else(local_rail::Rail::default, local_rail::Rail::from_limits);
                    }
                    self.y_scroller_grabbed_at = None;
                    self.scroll_area_touched_at = None;
                    self.navigation_focused = false;
                    self.last_scrolled = None;
                    self.last_notified = None;
                }
            }
        }
        self.content_anchor = anchor;
        self.offset_y = Offset::Absolute(current.clamp(0.0, max));
        if let Some(spring) = &mut self.spring {
            spring.target = spring.target.clamp(0.0, max);
            if current < 0.0 || current > max {
                self.spring = None;
            } else if (spring.target - current).abs() < 0.25 {
                self.finish_spring();
            }
        }
    }

    fn update_local_rail(&mut self, height: f32, max: f32) {
        if let Some(rail) = &mut self.local_rail {
            rail.follow(self.offset_y.absolute(0.0, max), height, max);
        }
    }

    fn local_range(&self, offset: f32, max: f32) -> Option<local_rail::Range> {
        self.local_rail.map(|rail| rail.current(offset, max))
    }

    fn release_local_drag(&mut self, max: f32) {
        if let Some(rail) = &mut self.local_rail {
            rail.release(self.offset_y.absolute(0.0, max), max);
        }
    }

    fn scroll_y_to_absolute(&mut self, offset: f32) {
        self.spring = None;
        self.vertical_feedback.activity = Some(Instant::now());
        self.offset_y = Offset::Absolute(offset);
    }

    fn drive_spring(&mut self, aim: ScrollTarget, max: f32, now: Instant) -> bool {
        if matches!(aim, ScrollTarget::By(delta) if delta.abs() < f32::EPSILON) {
            return false;
        }
        let _ = self.advance_spring(now);
        let current = self.offset_y.absolute(0.0, max);
        let direction = (aim.resolve(current) - current).signum();
        let (base, velocity) = self.spring
            .filter(|spring| (spring.target - current).signum() == direction
                && spring.velocity * direction >= 0.0)
            .map_or((current, 0.0), |spring| (spring.target, spring.velocity));
        let target = aim.resolve(base).clamp(0.0, max);
        if (target - current).abs() < 0.25 {
            self.spring = None;
            self.offset_y = Offset::Absolute(target);
            return false;
        }
        self.spring = Some(ScrollSpring { target, velocity, frame: now });
        true
    }

    fn finish_spring(&mut self) {
        if let Some(spring) = self.spring.take() {
            self.offset_y = Offset::Absolute(spring.target);
        }
    }

    fn advance_spring(&mut self, now: Instant) -> bool {
        let Some(spring) = &mut self.spring else { return false; };
        let dt = now.saturating_duration_since(spring.frame).as_secs_f32();
        spring.frame = now;
        let current = self.offset_y.absolute(0.0, f32::MAX);
        // Closed-form critical damping keeps the target monotonic across frame intervals.
        let distance = current - spring.target;
        let slope = spring.velocity + SPRING_RATE * distance;
        let decay = (-SPRING_RATE * dt).exp();
        let remaining = (distance + slope * dt) * decay;
        let next = spring.target + remaining;
        let position = next.clamp(current.min(spring.target), current.max(spring.target));
        if (position - spring.target).abs() < 0.25 {
            self.finish_spring();
            return false;
        }
        self.offset_y = Offset::Absolute(position);
        spring.velocity = if position == next { (slope - SPRING_RATE * (distance + slope * dt)) * decay } else { 0.0 };
        true
    }

    /// Apply a scrolling offset to the current [`State`], given the bounds of
    /// the [`Scrollable`] and its contents.
    pub fn scroll(
        &mut self,
        delta: Vector<f32>,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        self.spring = None;
        if bounds.height < content_bounds.height {
            self.offset_y = Offset::Absolute(
                (self.offset_y.absolute(bounds.height, content_bounds.height)
                    + delta.y)
                    .clamp(0.0, content_bounds.height - bounds.height),
            );
        }

        if bounds.width < content_bounds.width {
            self.offset_x = Offset::Absolute(
                (self.offset_x.absolute(bounds.width, content_bounds.width)
                    + delta.x)
                    .clamp(0.0, content_bounds.width - bounds.width),
            );
        }
    }

    /// Scrolls the [`Scrollable`] to a relative amount along the y axis.
    ///
    /// `0` represents scrollbar at the beginning, while `1` represents scrollbar at
    /// the end.
    pub fn scroll_y_to(
        &mut self,
        percentage: f32,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        self.spring = None;
        self.vertical_feedback.activity = Some(Instant::now());
        self.offset_y = Offset::Relative(percentage.clamp(0.0, 1.0));
        self.unsnap(bounds, content_bounds);
    }

    /// Scrolls the [`Scrollable`] to a relative amount along the x axis.
    ///
    /// `0` represents scrollbar at the beginning, while `1` represents scrollbar at
    /// the end.
    pub fn scroll_x_to(
        &mut self,
        percentage: f32,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        self.offset_x = Offset::Relative(percentage.clamp(0.0, 1.0));
        self.unsnap(bounds, content_bounds);
    }

    /// Snaps the scroll position to a [`RelativeOffset`].
    pub fn snap_to(&mut self, offset: RelativeOffset) {
        self.spring = None;
        self.offset_x = Offset::Relative(offset.x.clamp(0.0, 1.0));
        self.offset_y = Offset::Relative(offset.y.clamp(0.0, 1.0));
    }

    /// Scroll to the provided [`AbsoluteOffset`].
    pub fn scroll_to(&mut self, offset: AbsoluteOffset) {
        self.spring = None;
        self.offset_x = Offset::Absolute(offset.x.max(0.0));
        self.offset_y = Offset::Absolute(offset.y.max(0.0));
    }

    /// Scroll by the provided [`AbsoluteOffset`].
    pub fn scroll_by(
        &mut self,
        offset: AbsoluteOffset,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) {
        self.scroll(Vector::new(offset.x, offset.y), bounds, content_bounds);
    }

    /// Unsnaps the current scroll position, if snapped, given the bounds of the
    /// [`Scrollable`] and its contents.
    pub fn unsnap(&mut self, bounds: Rectangle, content_bounds: Rectangle) {
        self.offset_x = Offset::Absolute(
            self.offset_x.absolute(bounds.width, content_bounds.width),
        );
        self.offset_y = Offset::Absolute(
            self.offset_y.absolute(bounds.height, content_bounds.height),
        );
    }

    /// Returns the scrolling translation of the [`State`], given a [`Direction`],
    /// the bounds of the [`Scrollable`] and its contents.
    fn translation(
        &self,
        direction: Direction,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) -> Vector {
        Vector::new(
            if let Some(horizontal) = direction.horizontal() {
                self.offset_x.translation(
                    bounds.width,
                    content_bounds.width,
                    horizontal.alignment,
                )
            } else {
                0.0
            },
            if let Some(vertical) = direction.vertical() {
                self.offset_y.translation(
                    bounds.height,
                    content_bounds.height,
                    vertical.alignment,
                )
            } else {
                0.0
            },
        )
    }

    /// Returns whether any scroller is currently grabbed or not.
    pub fn scrollers_grabbed(&self) -> bool {
        self.x_scroller_grabbed_at.is_some()
            || self.y_scroller_grabbed_at.is_some()
    }
}

#[derive(Debug)]
/// State of both [`Scrollbar`]s.
struct Scrollbars {
    y: Option<internals::Scrollbar>,
    x: Option<internals::Scrollbar>,
}

impl Scrollbars {
    /// Create y and/or x scrollbar(s) if content is overflowing the [`Scrollable`] bounds.
    fn new(
        state: &State,
        direction: Direction,
        bounds: Rectangle,
        content_bounds: Rectangle,
    ) -> Self {
        let translation = state.translation(direction, bounds, content_bounds);

        let show_scrollbar_x = direction.horizontal().filter(|scrollbar| {
            scrollbar.spacing.is_some() || content_bounds.width > bounds.width
        });

        let show_scrollbar_y = direction.vertical().filter(|scrollbar| {
            scrollbar.spacing.is_some() || content_bounds.height > bounds.height
        });

        let y_scrollbar = if let Some(vertical) = show_scrollbar_y {
            let Scrollbar {
                width,
                margin,
                scroller_width,
                ..
            } = *vertical;

            // Adjust the height of the vertical scrollbar if the horizontal scrollbar
            // is present
            let x_scrollbar_height = show_scrollbar_x
                .map_or(0.0, |h| h.width.max(h.scroller_width) + h.margin);

            let total_scrollbar_width =
                width.max(scroller_width) + 2.0 * margin;

            // Total bounds of the scrollbar + margin + scroller width
            let total_scrollbar_bounds = Rectangle {
                x: bounds.x + bounds.width - total_scrollbar_width,
                y: bounds.y,
                width: total_scrollbar_width,
                height: (bounds.height - x_scrollbar_height).max(0.0),
            };

            // Bounds of just the scrollbar
            let scrollbar_bounds = Rectangle {
                x: bounds.x + bounds.width
                    - total_scrollbar_width / 2.0
                    - width / 2.0,
                y: bounds.y,
                width,
                height: (bounds.height - x_scrollbar_height).max(0.0),
            };

            let max = (content_bounds.height - bounds.height).max(0.0);
            let range = state.local_range(translation.y, max);
            let ratio = bounds.height / (bounds.height + max);

            let scroller = if max <= 0.0 || scrollbar_bounds.height <= 0.0 || ratio >= 1.0 {
                None
            } else {
                let scroller_height = range.map_or_else(
                    || (scrollbar_bounds.height * ratio).max(2.0),
                    |rail| rail.thumb_height(scrollbar_bounds.height, bounds.height),
                );
                let relative = range.map_or_else(
                    || (translation.y / max.max(1.0)).clamp(0.0, 1.0),
                    |rail| rail.progress(translation.y),
                );
                let scroller_offset = relative * (scrollbar_bounds.height - scroller_height).max(0.0);

                let scroller_bounds = Rectangle {
                    x: bounds.x + bounds.width
                        - total_scrollbar_width / 2.0
                        - scroller_width / 2.0,
                    y: (scrollbar_bounds.y + scroller_offset).max(0.0),
                    width: scroller_width,
                    height: scroller_height,
                };

                Some(internals::Scroller {
                    bounds: scroller_bounds,
                })
            };

            Some(internals::Scrollbar {
                total_bounds: total_scrollbar_bounds,
                bounds: scrollbar_bounds,
                scroller,
                alignment: vertical.alignment,
            })
        } else {
            None
        };

        let x_scrollbar = if let Some(horizontal) = show_scrollbar_x {
            let Scrollbar {
                width,
                margin,
                scroller_width,
                ..
            } = *horizontal;

            // Need to adjust the width of the horizontal scrollbar if the vertical scrollbar
            // is present
            let scrollbar_y_width = y_scrollbar
                .map_or(0.0, |scrollbar| scrollbar.total_bounds.width);

            let total_scrollbar_height =
                width.max(scroller_width) + 2.0 * margin;

            // Total bounds of the scrollbar + margin + scroller width
            let total_scrollbar_bounds = Rectangle {
                x: bounds.x,
                y: bounds.y + bounds.height - total_scrollbar_height,
                width: (bounds.width - scrollbar_y_width).max(0.0),
                height: total_scrollbar_height,
            };

            // Bounds of just the scrollbar
            let scrollbar_bounds = Rectangle {
                x: bounds.x,
                y: bounds.y + bounds.height
                    - total_scrollbar_height / 2.0
                    - width / 2.0,
                width: (bounds.width - scrollbar_y_width).max(0.0),
                height: width,
            };

            let ratio = bounds.width / content_bounds.width;

            let scroller = if ratio >= 1.0 {
                None
            } else {
                // min width for easier grabbing with extra wide content
                let scroller_length = (scrollbar_bounds.width * ratio).max(2.0);
                let scroller_offset =
                    translation.x * ratio * scrollbar_bounds.width
                        / bounds.width;

                let scroller_bounds = Rectangle {
                    x: (scrollbar_bounds.x + scroller_offset).max(0.0),
                    y: bounds.y + bounds.height
                        - total_scrollbar_height / 2.0
                        - scroller_width / 2.0,
                    width: scroller_length,
                    height: scroller_width,
                };

                Some(internals::Scroller {
                    bounds: scroller_bounds,
                })
            };

            Some(internals::Scrollbar {
                total_bounds: total_scrollbar_bounds,
                bounds: scrollbar_bounds,
                scroller,
                alignment: horizontal.alignment,
            })
        } else {
            None
        };

        Self {
            y: y_scrollbar,
            x: x_scrollbar,
        }
    }

    fn is_mouse_over(&self, cursor: mouse::Cursor) -> (bool, bool) {
        if let Some(cursor_position) = cursor.position() {
            (
                self.y
                    .as_ref()
                    .map(|scrollbar| scrollbar.is_mouse_over(cursor_position))
                    .unwrap_or(false),
                self.x
                    .as_ref()
                    .map(|scrollbar| scrollbar.is_mouse_over(cursor_position))
                    .unwrap_or(false),
            )
        } else {
            (false, false)
        }
    }

    fn grab_y_scroller(&self, cursor_position: Point) -> Option<f32> {
        let scrollbar = self.y?;
        let scroller = scrollbar.scroller?;

        if scrollbar.total_bounds.contains(cursor_position) {
            Some(if scroller.bounds.contains(cursor_position) {
                (cursor_position.y - scroller.bounds.y) / scroller.bounds.height
            } else {
                0.5
            })
        } else {
            None
        }
    }

    fn grab_x_scroller(&self, cursor_position: Point) -> Option<f32> {
        let scrollbar = self.x?;
        let scroller = scrollbar.scroller?;

        if scrollbar.total_bounds.contains(cursor_position) {
            Some(if scroller.bounds.contains(cursor_position) {
                (cursor_position.x - scroller.bounds.x) / scroller.bounds.width
            } else {
                0.5
            })
        } else {
            None
        }
    }

    fn active(&self) -> bool {
        self.y.is_some() || self.x.is_some()
    }
}

pub(super) mod internals {
    use crate::core::{Point, Rectangle};

    use super::Anchor;

    #[derive(Debug, Copy, Clone)]
    pub struct Scrollbar {
        pub total_bounds: Rectangle,
        pub bounds: Rectangle,
        pub scroller: Option<Scroller>,
        pub alignment: Anchor,
    }

    impl Scrollbar {
        /// Returns whether the mouse is over the scrollbar or not.
        pub fn is_mouse_over(&self, cursor_position: Point) -> bool {
            self.total_bounds.contains(cursor_position)
        }

        /// Returns the y-axis scrolled percentage from the cursor position.
        pub fn scroll_percentage_y(
            &self,
            grabbed_at: f32,
            cursor_position: Point,
        ) -> f32 {
            if let Some(scroller) = self.scroller {
                let percentage = (cursor_position.y
                    - self.bounds.y
                    - scroller.bounds.height * grabbed_at)
                    / (self.bounds.height - scroller.bounds.height);

                match self.alignment {
                    Anchor::Start => percentage,
                    Anchor::End => 1.0 - percentage,
                }
            } else {
                0.0
            }
        }

        /// Returns the x-axis scrolled percentage from the cursor position.
        pub fn scroll_percentage_x(
            &self,
            grabbed_at: f32,
            cursor_position: Point,
        ) -> f32 {
            if let Some(scroller) = self.scroller {
                let percentage = (cursor_position.x
                    - self.bounds.x
                    - scroller.bounds.width * grabbed_at)
                    / (self.bounds.width - scroller.bounds.width);

                match self.alignment {
                    Anchor::Start => percentage,
                    Anchor::End => 1.0 - percentage,
                }
            } else {
                0.0
            }
        }
    }

    /// The handle of a [`Scrollbar`].
    #[derive(Debug, Clone, Copy)]
    pub struct Scroller {
        /// The bounds of the [`Scroller`].
        pub bounds: Rectangle,
    }
}

/// The possible status of a [`Scrollable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The [`Scrollable`] can be interacted with.
    Active,
    /// The [`Scrollable`] is being hovered.
    Hovered {
        /// Indicates if the horizontal scrollbar is being hovered.
        is_horizontal_scrollbar_hovered: bool,
        /// Indicates if the vertical scrollbar is being hovered.
        is_vertical_scrollbar_hovered: bool,
    },
    /// The [`Scrollable`] is being dragged.
    Dragged {
        /// Indicates if the horizontal scrollbar is being dragged.
        is_horizontal_scrollbar_dragged: bool,
        /// Indicates if the vertical scrollbar is being dragged.
        is_vertical_scrollbar_dragged: bool,
    },
}

/// The appearance of a scrollable.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    /// The [`container::Style`] of a scrollable.
    pub container: container::Style,
    /// The vertical [`Rail`] appearance.
    pub vertical_rail: Rail,
    /// The horizontal [`Rail`] appearance.
    pub horizontal_rail: Rail,
    /// The [`Background`] of the gap between a horizontal and vertical scrollbar.
    pub gap: Option<Background>,
}

/// The appearance of the scrollbar of a scrollable.
#[derive(Debug, Clone, Copy)]
pub struct Rail {
    /// The [`Background`] of a scrollbar.
    pub background: Option<Background>,
    /// The [`Border`] of a scrollbar.
    pub border: Border,
    /// The appearance of the [`Scroller`] of a scrollbar.
    pub scroller: Scroller,
}

/// The appearance of the scroller of a scrollable.
#[derive(Debug, Clone, Copy)]
pub struct Scroller {
    /// The [`Color`] of the scroller.
    pub color: Color,
    /// The [`Border`] of the scroller.
    pub border: Border,
}

/// The theme catalog of a [`Scrollable`].
pub trait Catalog {
    /// The item class of the [`Catalog`].
    type Class<'a>;

    /// The default class produced by the [`Catalog`].
    fn default<'a>() -> Self::Class<'a>;

    /// The [`Style`] of a class with the given status.
    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style;
}

/// A styling function for a [`Scrollable`].
pub type StyleFn<'a, Theme> = Box<dyn Fn(&Theme, Status) -> Style + 'a>;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Self>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(default)
    }

    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// The default style of a [`Scrollable`].
pub fn default(theme: &Theme, status: Status) -> Style {
    let palette = theme.extended_palette();

    let scrollbar = Rail {
        background: Some(palette.background.weak.color.into()),
        border: border::rounded(2),
        scroller: Scroller {
            color: palette.background.strong.color,
            border: border::rounded(2),
        },
    };

    match status {
        Status::Active => Style {
            container: container::Style::default(),
            vertical_rail: scrollbar,
            horizontal_rail: scrollbar,
            gap: None,
        },
        Status::Hovered {
            is_horizontal_scrollbar_hovered,
            is_vertical_scrollbar_hovered,
        } => {
            let hovered_scrollbar = Rail {
                scroller: Scroller {
                    color: palette.primary.strong.color,
                    ..scrollbar.scroller
                },
                ..scrollbar
            };

            Style {
                container: container::Style::default(),
                vertical_rail: if is_vertical_scrollbar_hovered {
                    hovered_scrollbar
                } else {
                    scrollbar
                },
                horizontal_rail: if is_horizontal_scrollbar_hovered {
                    hovered_scrollbar
                } else {
                    scrollbar
                },
                gap: None,
            }
        }
        Status::Dragged {
            is_horizontal_scrollbar_dragged,
            is_vertical_scrollbar_dragged,
        } => {
            let dragged_scrollbar = Rail {
                scroller: Scroller {
                    color: palette.primary.base.color,
                    ..scrollbar.scroller
                },
                ..scrollbar
            };

            Style {
                container: container::Style::default(),
                vertical_rail: if is_vertical_scrollbar_dragged {
                    dragged_scrollbar
                } else {
                    scrollbar
                },
                horizontal_rail: if is_horizontal_scrollbar_dragged {
                    dragged_scrollbar
                } else {
                    scrollbar
                },
                gap: None,
            }
        }
    }
}
