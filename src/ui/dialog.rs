//! Immediate dialog animation state and centered scale container
//!
//! Enters `Phase::Opening` immediately so the first frame is interactive, scaling smoothly from `0.84 -> 1.0`,
//! closes snappier, and respects the OS reduced-motion setting

use crate::renderer::glass_shader::FocusRegions;
use iced::advanced::graphics::core::Transformation;
use iced::advanced::{
    Clipboard, Layout, Renderer as _, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, operation},
};
use iced::{Color, Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector, mouse};
use std::cell::Cell;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Create,
    Join,
    RoomSettings,
    Relay,
    PortMap,
    Close,
    ExitSave,
    SkinNotice,
    StartupNotice,
    Nickname,
    ThemeSelection,
    ReleaseUpdate,
    Announcement,
    DisableReleaseFeed(bool),
    CloseRoom,
    Kick,
    RoomEnded,
    LeaveRoom(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum After {
    Dismiss,
    Open(Kind),
    SaveRoomSettings,
    RelayPrompt,
    Create,
    Relay(bool),
    PortMap(bool),
    Exit,
    RetryExit,
    DiscardExit,
    AcknowledgeSkinNotice,
    AcknowledgeStartupNotice,
    NicknameReady,
    ThemeReady,
    DownloadRelease,
    DismissRelease,
    DisableReleaseFeed(bool),
    ReadAnnouncement,
    CloseRoom,
    ReturnToLobby,
    LeaveRoom(u32),
}

#[derive(Clone, Copy, Debug)]
pub enum Phase {
    Opening(Instant),
    Open,
    Closing {
        started: Instant,
        from: f32,
        from_scale: f32,
        after: After,
    },
}

pub struct Dialog {
    pub kind: Kind,
    pub phase: Phase,
    opening_armed: bool,
}

impl Dialog {
    pub const OPEN_DURATION: Duration = Duration::from_millis(320);
    pub const CLOSE_DURATION: Duration = Duration::from_millis(280);
    const RELAY_CLOSE_DURATION: Duration = Duration::from_millis(200);
    pub const MIN_SCALE: f32 = 0.84;

    pub fn open(kind: Kind, now: Instant, reduced: bool) -> Self {
        Self {
            kind,
            phase: if reduced {
                Phase::Open
            } else {
                Phase::Opening(now)
            },
            opening_armed: !reduced,
        }
    }

    pub fn is_animating(&self) -> bool {
        !matches!(self.phase, Phase::Open)
    }

    pub fn is_closing(&self) -> bool {
        matches!(self.phase, Phase::Closing { .. })
    }

    fn close_duration(&self) -> Duration {
        if matches!(self.kind, Kind::Relay | Kind::RoomSettings) { Self::RELAY_CLOSE_DURATION } else { Self::CLOSE_DURATION }
    }

    pub fn progress(&self, now: Instant) -> f32 {
        match self.phase {
            Phase::Opening(started) => {
                if self.opening_armed {
                    return 0.0;
                }
                let t = (now.saturating_duration_since(started).as_secs_f32()
                    / Self::OPEN_DURATION.as_secs_f32())
                .clamp(0.0, 1.0);
                super::motion::ease_out(t)
            }
            Phase::Open => 1.0,
            Phase::Closing { started, from, .. } => {
                let t = (now.saturating_duration_since(started).as_secs_f32()
                    / self.close_duration().as_secs_f32())
                .clamp(0.0, 1.0);
                from * (1.0 - t * t * (3.0 - 2.0 * t))
            }
        }
    }

    pub fn scale_at(&self, now: Instant) -> f32 {
        match self.phase {
            Phase::Opening(started) => {
                if self.opening_armed {
                    return Self::MIN_SCALE;
                }
                let t = super::motion::progress(started, now, Self::OPEN_DURATION);
                let overshoot = 1.48;
                let x = t - 1.0;
                let spring = 1.0 + (overshoot + 1.0) * x.powi(3) + overshoot * x * x;
                Self::MIN_SCALE + (1.0 - Self::MIN_SCALE) * spring
            }
            Phase::Open => 1.0,
            Phase::Closing {
                started,
                from_scale,
                ..
            } => {
                let t = super::motion::progress(started, now, self.close_duration());
                from_scale + (Self::MIN_SCALE - from_scale) * t * t * (3.0 - 2.0 * t)
            }
        }
    }

    pub fn close(&mut self, now: Instant, after: After) {
        if !self.is_closing() {
            self.phase = Phase::Closing {
                started: now,
                from: self.progress(now),
                from_scale: self.scale_at(now),
                after,
            };
            self.opening_armed = false;
        }
    }

    pub fn tick(&mut self, now: Instant, reduced: bool) -> Option<After> {
        if let Phase::Opening(started) = &mut self.phase
            && self.opening_armed
        {
            self.opening_armed = false;
            if !reduced {
                // Anchor the spring curve to the first delivered frame so cold layout/glyph shaping does not skip it.
                *started = now;
                return None;
            }
        }
        match self.phase {
            Phase::Opening(started)
                if reduced || now.saturating_duration_since(started) >= Self::OPEN_DURATION =>
            {
                self.phase = Phase::Open;
            }
            Phase::Closing { started, after, .. }
                if reduced || now.saturating_duration_since(started) >= self.close_duration() =>
            {
                return Some(after);
            }
            _ => {}
        }
        None
    }
}

struct Animated<'a, Message> {
    panel: Element<'a, Message>,
    scale: f32,
    opacity: f32,
    optical_focus: Option<(FocusRegions, f32)>,
    press_feedback: bool,
    offset: Vector,
    inert: bool,
    target: Option<(super::onboarding::Targets, super::onboarding::Target, f32)>,
    remember_focus: bool,
    clip_slide: bool,
    glow: Option<Color>,
    focus_change: Option<fn(bool) -> Message>,
    reflow: bool,
}

pub fn scale<'a, Message: 'a>(
    panel: Element<'a, Message>,
    scale: f32,
    glow: Color,
) -> Element<'a, Message> {
    morph(panel, scale, 1.0, glow)
}

pub fn morph<'a, Message: 'a>(
    panel: Element<'a, Message>,
    scale: f32,
    opacity: f32,
    glow: Color,
) -> Element<'a, Message> {
    Element::new(Animated::morph(panel, scale, opacity, glow))
}

pub(super) fn optical_focus<'a, Message: 'a>(
    panel: Element<'a, Message>,
    focus: Option<&FocusRegions>,
    scale: f32,
    opacity: f32,
    blur: f32,
) -> Element<'a, Message> {
    let mut panel = Animated::morph(panel, scale, opacity, Color::TRANSPARENT);
    panel.optical_focus = focus.filter(|_| blur > 0.12).map(|regions| (regions.clone(), blur));
    Element::new(panel)
}

impl<'a, Message> Animated<'a, Message> {
    fn morph(panel: Element<'a, Message>, scale: f32, opacity: f32, glow: Color) -> Self {
        Self {
            panel,
            opacity: opacity.clamp(0.0, 1.0),
            optical_focus: None,
            press_feedback: false,
            scale: scale.clamp(0.5, 1.16),
            offset: Vector::ZERO,
            inert: false,
            target: None,
            remember_focus: false,
            clip_slide: false,
            glow: (glow.a > 0.0).then_some(glow),
            focus_change: None,
            reflow: false,
        }
    }
}

pub(super) fn press_feedback<'a, Message: 'a>(
    panel: Element<'a, Message>,
    scale: f32,
    animate: bool,
) -> Element<'a, Message> {
    Element::new(Animated {
        panel,
        scale,
        opacity: 1.0,
        optical_focus: None,
        press_feedback: animate,
        offset: Vector::ZERO,
        inert: false,
        target: None,
        remember_focus: false,
        clip_slide: false,
        glow: None,
        focus_change: None,
        reflow: false,
    })
}

pub fn inert<'a, Message: 'a>(panel: Element<'a, Message>, inert: bool) -> Element<'a, Message> {
    Element::new(Animated {
        panel,
        scale: 1.0,
        opacity: 1.0,
        optical_focus: None,
        press_feedback: false,
        offset: Vector::ZERO,
        inert,
        target: None,
        remember_focus: true,
        clip_slide: false,
        glow: None,
        focus_change: None,
        reflow: false,
    })
}

pub fn responsive<'a, Message: 'a>(
    panel: Element<'a, Message>,
    enabled: bool,
) -> Element<'a, Message> {
    if !enabled {
        return panel;
    }
    Element::new(Animated {
        panel,
        scale: 1.0,
        opacity: 1.0,
        optical_focus: None,
        press_feedback: false,
        offset: Vector::ZERO,
        inert: false,
        target: None,
        remember_focus: false,
        clip_slide: false,
        glow: None,
        focus_change: None,
        reflow: true,
    })
}

pub fn slide<'a, Message: 'a>(panel: Element<'a, Message>, offset: f32) -> Element<'a, Message> {
    slide_by(panel, Vector::new(0.0, offset))
}

pub fn slide_by<'a, Message: 'a>(
    panel: Element<'a, Message>,
    offset: Vector,
) -> Element<'a, Message> {
    Element::new(Animated {
        panel,
        scale: 1.0,
        opacity: 1.0,
        optical_focus: None,
        press_feedback: false,
        offset,
        inert: false,
        target: None,
        remember_focus: false,
        clip_slide: false,
        glow: None,
        focus_change: None,
        reflow: false,
    })
}

pub(super) fn page_slide<'a, Message: 'a>(
    panel: Element<'a, Message>,
    offset: Vector,
    inert: bool,
) -> Element<'a, Message> {
    let mut page = Animated::morph(panel, 1.0, 1.0, Color::TRANSPARENT);
    page.offset = offset;
    page.inert = inert;
    page.remember_focus = true;
    page.clip_slide = true;
    Element::new(page)
}

pub fn guide_target<'a, Message: 'a>(
    panel: Element<'a, Message>,
    targets: Option<&super::onboarding::Targets>,
    id: super::onboarding::Target,
    radius: f32,
) -> Element<'a, Message> {
    let Some(targets) = targets else { return panel };
    Element::new(Animated {
        panel,
        scale: 1.0,
        opacity: 1.0,
        optical_focus: None,
        press_feedback: false,
        offset: Vector::ZERO,
        inert: false,
        target: Some((targets.clone(), id, radius)),
        remember_focus: false,
        clip_slide: false,
        glow: None,
        focus_change: None,
        reflow: false,
    })
}

pub fn watch_focus<'a, Message: 'a>(
    panel: Element<'a, Message>,
    notify: fn(bool) -> Message,
) -> Element<'a, Message> {
    Element::new(Animated {
        panel,
        scale: 1.0,
        opacity: 1.0,
        optical_focus: None,
        press_feedback: false,
        offset: Vector::ZERO,
        inert: false,
        target: None,
        remember_focus: false,
        clip_slide: false,
        glow: None,
        focus_change: Some(notify),
        reflow: false,
    })
}

#[derive(Default)]
struct PanelState {
    focused: bool,
    pressed: bool,
    reflow: Cell<Reflow>,
    was_inert: bool,
    close_composition: bool,
    restore_next: bool,
    focus: Option<Id>,
}

const REFLOW_DURATION: Duration = Duration::from_millis(135);

#[derive(Clone, Copy, Default)]
struct Reflow {
    layout: Option<(Rectangle, Size)>,
    motion: Option<(Instant, Vector, f32)>,
}

impl Reflow {
    fn sample(self, now: Instant) -> (Vector, f32) {
        self.motion
            .map_or((Vector::ZERO, 1.0), |(start, from, scale)| {
                let t = 1.0
                    - super::motion::ease_out(super::motion::progress(start, now, REFLOW_DURATION));
                (from * t, 1.0 + (scale - 1.0) * t)
            })
    }

    fn observe(&mut self, bounds: Rectangle, viewport: Size, now: Instant) {
        if let Some((previous, size)) = self.layout.replace((bounds, viewport))
            && size != viewport
            && previous != bounds
        {
            let (offset, scale) = self.sample(now);
            let shift = previous.center() - bounds.center() + offset;
            let from = Vector::new(shift.x.clamp(-22.0, 22.0), shift.y.clamp(-22.0, 22.0));
            let scale = (scale * previous.width / bounds.width.max(1.0)).clamp(0.94, 1.06);
            self.motion = Some((now, from, scale));
        }
        if self
            .motion
            .is_some_and(|(start, _, _)| now.saturating_duration_since(start) >= REFLOW_DURATION)
        {
            self.motion = None;
        }
    }
}

#[derive(Default)]
struct FocusedInput(Option<Id>);

impl Operation for FocusedInput {
    fn container(
        &mut self,
        _: Option<&Id>,
        _: Rectangle,
        children: &mut dyn FnMut(&mut dyn Operation),
    ) {
        children(self);
    }

    fn focusable(&mut self, state: &mut dyn operation::Focusable, id: Option<&Id>) {
        if state.is_focused() {
            self.0 = id.cloned();
        }
    }
}

fn translated_cursor(cursor: mouse::Cursor, offset: Vector) -> mouse::Cursor {
    cursor
        .position()
        .map_or(mouse::Cursor::Unavailable, |point| {
            mouse::Cursor::Available(point - offset)
        })
}

fn unscale_cursor(cursor: mouse::Cursor, bounds: Rectangle, scale: f32) -> mouse::Cursor {
    if (scale - 1.0).abs() < 1e-4 {
        return cursor;
    }
    let Some(pos) = cursor.position() else {
        return cursor;
    };
    let c = bounds.center();
    let inv = 1.0 / scale.max(0.01);
    let mapped = Point::new(c.x + (pos.x - c.x) * inv, c.y + (pos.y - c.y) * inv);
    match cursor {
        mouse::Cursor::Available(_) => mouse::Cursor::Available(mapped),
        mouse::Cursor::Unavailable => mouse::Cursor::Unavailable,
    }
}

impl<Message> Animated<'_, Message> {
    fn map_cursor(
        &self,
        cursor: mouse::Cursor,
        bounds: Rectangle,
        reflow: (Vector, f32),
    ) -> mouse::Cursor {
        unscale_cursor(
            translated_cursor(cursor, self.offset + reflow.0),
            bounds,
            self.scale * reflow.1,
        )
    }
}

impl<Message> Widget<Message, Theme, Renderer> for Animated<'_, Message> {
    fn tag(&self) -> iced::advanced::widget::tree::Tag {
        iced::advanced::widget::tree::Tag::of::<PanelState>()
    }

    fn state(&self) -> iced::advanced::widget::tree::State {
        iced::advanced::widget::tree::State::new(PanelState::default())
    }

    fn size(&self) -> Size<Length> {
        self.panel.as_widget().size()
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.panel)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&[&self.panel]);
        let state = tree.state.downcast_mut::<PanelState>();
        state.restore_next |= state.was_inert && !self.inert;
        state.close_composition |= !state.was_inert && self.inert;
        state.was_inert = self.inert;
    }

    fn layout(
        &self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.panel
            .as_widget()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if self.inert {
            return;
        }
        self.panel
            .as_widget()
            .operate(&mut tree.children[0], layout, renderer, operation);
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
        let state = tree.state.downcast_mut::<PanelState>();
        if self.inert {
            if std::mem::take(&mut state.close_composition) {
                let _ = self.panel.as_widget_mut().on_event(
                    &mut tree.children[0],
                    Event::InputMethod(iced::advanced::graphics::core::input_method::Event::Closed),
                    layout,
                    mouse::Cursor::Unavailable,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
            }
            return iced::event::Status::Ignored;
        }
        state.close_composition = false;
        if self.reflow
            && let Event::Window(iced::window::Event::RedrawRequested(now)) = &event
        {
            let flow = state.reflow.get_mut();
            flow.observe(layout.bounds(), viewport.size(), *now);
            if flow.motion.is_some() {
                shell.request_redraw(iced::window::RedrawRequest::At(
                    *now + Duration::from_millis(16),
                ));
            }
        }
        if self.remember_focus
            && std::mem::take(&mut state.restore_next)
            && let Some(target) = state.focus.take()
        {
            self.panel.as_widget().operate(
                &mut tree.children[0],
                layout,
                renderer,
                &mut operation::focusable::focus(target),
            );
        }
        if self.remember_focus
            && matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_))
                    | Event::Keyboard(iced::keyboard::Event::KeyPressed { .. })
            )
        {
            let mut focused = FocusedInput::default();
            self.panel
                .as_widget()
                .operate(&mut tree.children[0], layout, renderer, &mut focused);
            state.focus = focused.0;
        }
        if self.press_feedback {
            let pressed = match event {
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
                | Event::Touch(iced::touch::Event::FingerPressed { .. }) => cursor.is_over(layout.bounds()),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left) | mouse::Event::CursorLeft)
                | Event::Touch(iced::touch::Event::FingerLifted { .. } | iced::touch::Event::FingerLost { .. })
                | Event::Window(iced::window::Event::Unfocused) => false,
                _ => state.pressed,
            };
            if std::mem::replace(&mut state.pressed, pressed) != pressed {
                shell.request_redraw(iced::window::RedrawRequest::NextFrame);
            }
        }
        let reflow = state.reflow.get().sample(Instant::now());
        let mapped = self.map_cursor(cursor, layout.bounds(), reflow);
        let redraw = matches!(event, Event::Window(iced::window::Event::RedrawRequested(_)));
        let prior_ime = redraw.then(|| shell.take_input_method()).flatten();
        let status = self.panel.as_widget_mut().on_event(
            &mut tree.children[0],
            event,
            layout,
            mapped,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if redraw {
            let request = shell.take_input_method().map(|mut request| {
                let center = layout.bounds().center();
                let offset = self.offset + reflow.0;
                let press_scale = if self.press_feedback && state.pressed { 0.965 } else { 1.0 };
                let scale = self.scale * press_scale * reflow.1;
                request.caret.x = center.x + offset.x + (request.caret.x - center.x) * scale;
                request.caret.y = center.y + offset.y + (request.caret.y - center.y) * scale;
                request.caret.width *= scale;
                request.caret.height *= scale;
                request
            });
            if let Some(request) = prior_ime.or(request) {
                shell.request_input_method(request);
            }
        }
        if let Some(notify) = self.focus_change {
            let mut focused = FocusedInput::default();
            self.panel
                .as_widget()
                .operate(&mut tree.children[0], layout, renderer, &mut focused);
            let focused = focused.0.is_some() || super::skin_browser::ime_composing();
            if std::mem::replace(&mut state.focused, focused) != focused {
                shell.publish(notify(focused));
            }
        }
        status
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if self.inert {
            return mouse::Interaction::None;
        }
        let reflow = tree
            .state
            .downcast_ref::<PanelState>()
            .reflow
            .get()
            .sample(Instant::now());
        let mapped = self.map_cursor(cursor, layout.bounds(), reflow);
        self.panel.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            mapped,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        if self.inert {
            return None;
        }
        self.panel
            .as_widget_mut()
            .overlay(&mut tree.children[0], layout, renderer, translation)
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
        if self.offset.x != 0.0
            && (layout.bounds() + self.offset)
                .intersection(viewport)
                .is_none()
        {
            return;
        }
        let cursor = if self.inert {
            mouse::Cursor::Unavailable
        } else {
            cursor
        };
        let bounds = layout.bounds();
        if let Some((targets, id, radius)) = &self.target {
            targets.record(*id, bounds, *viewport, *radius);
        }
        let now = Instant::now();
        let flow = &tree.state.downcast_ref::<PanelState>().reflow;
        let mut current = flow.get();
        if self.reflow && current.layout.is_none() {
            current.observe(bounds, viewport.size(), now);
            flow.set(current);
        }
        let reflow = current.sample(now);
        let offset = self.offset + reflow.0;
        let pressed = self.press_feedback && tree.state.downcast_ref::<PanelState>().pressed;
        let press_scale = if pressed { 0.965 } else { 1.0 };
        let scale = self.scale * press_scale * reflow.1;
        let mapped = self.map_cursor(cursor, bounds, reflow);
        if let Some((focus, blur)) = &self.optical_focus
            && self.opacity > 0.0
            && matches!(renderer, Renderer::Primary(_))
        {
            let center = bounds.center() + offset;
            let size = Size::new(bounds.width * scale, bounds.height * scale);
            focus.record(
                Rectangle::new(Point::new(center.x - size.width / 2.0, center.y - size.height / 2.0), size),
                *blur,
            );
        }
        if (scale - 1.0).abs() < 1e-4
            && offset == Vector::ZERO
            && self.glow.is_none()
            && self.opacity >= 1.0
        {
            self.panel.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                layout,
                mapped,
                viewport,
            );
            return;
        }
        let center = layout.bounds().center();
        let transform = Transformation::translate(center.x + offset.x, center.y + offset.y)
            * Transformation::scale(scale)
            * Transformation::translate(-center.x, -center.y);
        let draw = |renderer: &mut Renderer, viewport: &Rectangle| {
            renderer.with_transformation(transform, |renderer| {
                self.panel.as_widget().draw(
                    &tree.children[0],
                    renderer,
                    theme,
                    style,
                    layout,
                    mapped,
                    viewport,
                );
                if let Some(glow) = self.glow
                    && let Some(point) = mapped.position_over(layout.bounds())
                {
                    renderer.with_layer(layout.bounds(), |renderer| {
                        for radius in [54.0, 41.0, 28.0] {
                            renderer.fill_quad(
                                iced::advanced::renderer::Quad {
                                    bounds: Rectangle::new(
                                        Point::new(point.x - radius, point.y - radius),
                                        Size::new(radius * 2.0, radius * 2.0),
                                    ),
                                    border: iced::Border {
                                        radius: radius.into(),
                                        ..iced::Border::default()
                                    },
                                    ..Default::default()
                                },
                                Color { a: 0.014, ..glow },
                            );
                        }
                    });
                }
            })
        };
        with_opacity(renderer, self.opacity, |renderer| {
            if self.clip_slide {
                if let Some(clip) = (bounds + offset).intersection(viewport) {
                    let local_viewport = clip + Vector::new(-offset.x, -offset.y);
                    renderer.with_layer(clip, |renderer| draw(renderer, &local_viewport));
                }
            } else {
                draw(renderer, viewport);
            }
        });
    }
}

pub(super) fn with_opacity(renderer: &mut Renderer, opacity: f32, draw: impl FnOnce(&mut Renderer)) {
    if opacity <= 0.0 { return; }
    let previous = if opacity < 1.0 && let Renderer::Primary(wgpu) = renderer {
        Some(wgpu.multiply_draw_opacity(opacity))
    } else {
        None
    };
    draw(renderer);
    if let (Some(previous), Renderer::Primary(wgpu)) = (previous, renderer) {
        wgpu.restore_draw_opacity(previous);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialog_opens_immediately_without_capture_wait_and_expands_from_center() {
        let t0 = Instant::now();
        let mut dlg = Dialog::open(Kind::Create, t0, false);
        assert!(matches!(dlg.phase, Phase::Opening(_)));
        assert!(dlg.is_animating());
        assert!((dlg.scale_at(t0) - Dialog::MIN_SCALE).abs() < 1e-4);

        let first_frame = t0 + Duration::from_millis(400);
        dlg.tick(first_frame, false);
        let mid = first_frame + Duration::from_millis(105);
        let mid_scale = dlg.scale_at(mid);
        assert!(
            mid_scale > 0.94 && mid_scale < 1.04,
            "mid_scale={mid_scale}"
        );

        let done = first_frame + Dialog::OPEN_DURATION;
        assert!(dlg.tick(done, false).is_none());
        assert!(matches!(dlg.phase, Phase::Open));
        assert!(!dlg.is_animating());
        assert!((dlg.scale_at(done) - 1.0).abs() < 1e-4);

        dlg.close(done, After::Dismiss);
        assert!(dlg.is_animating());
        let after = dlg.tick(done + Dialog::CLOSE_DURATION, false);
        assert_eq!(after, Some(After::Dismiss));
    }

    #[test]
    fn relay_close_keeps_the_current_pose_and_defers_its_action() {
        let now = Instant::now();
        let mut unpainted = Dialog::open(Kind::Relay, now, false);
        let close = now + Duration::from_millis(100);
        unpainted.close(close, After::Dismiss);
        assert_eq!(unpainted.progress(close), 0.0);
        assert_eq!(unpainted.scale_at(close), Dialog::MIN_SCALE);

        let mut relay = Dialog::open(Kind::Relay, now, false);
        relay.tick(now, false);
        let progress = relay.progress(close);
        let scale = relay.scale_at(close);
        relay.close(close, After::Dismiss);
        assert_eq!(relay.progress(close), progress);
        assert_eq!(relay.scale_at(close), scale);
        assert!(relay.tick(close + Duration::from_millis(199), false).is_none());
        assert_eq!(relay.tick(close + Duration::from_millis(200), false), Some(After::Dismiss));
    }

    #[test]
    fn dialog_respects_reduced_motion_instantly() {
        let t0 = Instant::now();
        let mut dlg = Dialog::open(Kind::Close, t0, true);
        assert!(matches!(dlg.phase, Phase::Open));
        assert!((dlg.scale_at(t0) - 1.0).abs() < 1e-4);

        dlg.close(t0, After::Dismiss);
        assert_eq!(dlg.tick(t0, true), Some(After::Dismiss));
    }
}
