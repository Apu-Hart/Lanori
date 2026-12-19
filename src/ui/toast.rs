use crate::ui::theme::{DANGER, SUCCESS, TEXT_PRIMARY, WARNING};
use iced::widget::{Space, button, container, mouse_area, row, stack, text};
use iced::{Alignment, Border, Color, Element, Length, Padding, Shadow, Vector};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{Message, dialog, motion};

const LIFETIME: Duration = Duration::from_millis(3800);
const ENTER: Duration = Duration::from_millis(210);
const EXIT: Duration = Duration::from_millis(200);
const LIMIT: usize = 8;
const CARD_HEIGHT: f32 = 62.0;
const GAP: f32 = 7.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

struct ToastItem {
    message: String,
    kind: ToastKind,
    action_url: Option<String>,
    appeared: Instant,
    remaining: Duration,
    exit: Option<Instant>,
    depth: f32,
}

impl ToastItem {
    fn needs_display(&self) -> bool {
        self.action_url.is_some() || matches!(self.kind, ToastKind::Warning | ToastKind::Error)
    }
}

#[derive(Clone, Debug)]
pub enum ToastMessage {
    Hover(bool),
    Toggle,
    Collapse,
}

#[derive(Default)]
pub struct ToastQueue {
    items: VecDeque<ToastItem>,
    updated_at: Option<Instant>,
    expanded: motion::Spring,
    hovered: bool,
}

impl ToastQueue {
    /// Enqueue a short toast message, deduplicating identical ones
    pub fn push(
        &mut self,
        message: impl Into<String>,
        kind: ToastKind,
        action_url: Option<String>,
    ) {
        let message = sanitize_toast_copy(&message.into());
        if message.is_empty() {
            return;
        }
        let now = Instant::now();
        self.advance(now);
        // Repeated notices share one timer while they are queued.
        if let Some(existing) = self
            .items
            .iter_mut()
            .find(|item| item.exit.is_none() && item.message == message && item.kind == kind)
        {
            existing.remaining = LIFETIME;
            if action_url.is_some() {
                existing.action_url = action_url;
            }
            return;
        }
        if self.items.len() >= LIMIT
            && let Some(index) = self.items.iter().rposition(|item| {
                !item.needs_display() || item.remaining.is_zero()
            })
        {
            self.items.remove(index);
        }
        self.items.push_front(ToastItem {
            message,
            kind,
            action_url,
            appeared: now,
            remaining: LIFETIME,
            exit: None,
            depth: 0.0,
        });
    }

    pub(super) fn interact(&mut self, message: ToastMessage, animate: bool) {
        self.tick();
        match message {
            ToastMessage::Hover(value) => self.hovered = value,
            ToastMessage::Toggle if self.count() > 1 || self.expanded.open => {
                self.expanded.set(!self.expanded.open, animate);
            }
            ToastMessage::Collapse => {
                self.hovered = false;
                self.expanded.set(false, animate);
            }
            ToastMessage::Toggle => {}
        }
    }

    pub fn tick(&mut self) {
        self.advance(Instant::now());
    }

    fn advance(&mut self, now: Instant) {
        let last = self.updated_at.replace(now).unwrap_or(now);
        let elapsed = now.saturating_duration_since(last);
        let pause = self.hovered || self.expanded.open || self.expanded.position > 0.02;
        self.expanded.advance(now);
        let front_exit = self.items.front().and_then(|item| item.exit);
        for (index, item) in self.items.iter_mut().enumerate() {
            if !pause && item.exit.is_none() {
                let displayed = if item.needs_display() {
                    if index == 0 && item.depth <= 0.15 {
                        now.saturating_duration_since(last.max(item.appeared + ENTER))
                    } else {
                        Duration::ZERO
                    }
                } else {
                    elapsed
                };
                item.remaining = item.remaining.saturating_sub(displayed);
                if index > 0 && item.remaining.is_zero() {
                    item.exit = Some(front_exit.unwrap_or(now));
                }
            }
        }
        self.items.retain(|item| {
            item.exit.is_none_or(|exit| now.saturating_duration_since(exit) < EXIT)
        });
        if !pause && !self.items.iter().skip(1).any(|item| item.remaining.is_zero())
            && let Some(front) = self.items.front_mut()
            && front.remaining.is_zero()
            && front.exit.is_none()
        {
            front.exit = Some(now);
        }
        for (index, item) in self.items.iter_mut().enumerate() {
            if item.exit.is_none() {
                item.depth = motion::approach(item.depth, index as f32, elapsed.as_secs_f32().min(0.05), 24.0);
            }
        }
        if self.items.is_empty() {
            self.updated_at = None;
            self.hovered = false;
            self.expanded = motion::Spring::default();
        }
    }

    fn count(&self) -> usize {
        self.items.iter().filter(|item| item.exit.is_none()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn is_animating(&self) -> bool {
        self.expanded.frame.is_some()
            || self
                .items
                .iter()
                .enumerate()
                .any(|(index, item)| {
                    item.exit.is_none()
                        && ((index as f32 - item.depth).abs() > 0.006 || item.appeared.elapsed() < ENTER)
                })
            || self.items.iter().any(|item| item.exit.is_some())
    }

    pub fn view(
        &self,
        window_width: f32,
        window_height: f32,
        accent: Color,
        animate: bool,
    ) -> Element<'_, Message> {
        let now = Instant::now();
        let count = self.count();
        let available = (window_width - super::dock::DOCK_WIDTH) * 0.5 - 29.0;
        let beside_dock = available >= 240.0;
        let width = if beside_dock {
            available.min(306.0)
        } else {
            292.0
        };
        let bottom = if beside_dock {
            18.0
        } else {
            super::dock::DOCK_HEIGHT + 24.0
        };
        let expanded = if animate {
            self.expanded.position.clamp(0.0, 1.0)
        } else {
            f32::from(self.expanded.open)
        };
        let depths = self.items.len().saturating_sub(1);
        let collapsed = CARD_HEIGHT + depths.min(2) as f32 * GAP;
        let total =
            collapsed + (CARD_HEIGHT + depths as f32 * (CARD_HEIGHT + GAP) - collapsed) * expanded;
        let height = total.min((window_height - bottom - 71.0).max(CARD_HEIGHT));
        let mut cards = stack![Space::new(width, total)].width(width).height(total);
        let gap = GAP + CARD_HEIGHT * expanded;
        let depth_at = |index: usize| if animate { self.items[index].depth } else { index as f32 };
        for (index, item) in self.items.iter().enumerate().rev() {
            let depth = depth_at(index);
            let visible = expanded + (1.0 - expanded) * (3.0 - depth).clamp(0.0, 1.0);
            if visible <= 0.0 {
                continue;
            }
            let shift = depth * gap;
            let enter = if animate {
                motion::ease_out(motion::progress(item.appeared, now, ENTER))
            } else {
                1.0
            };
            let exit = item.exit.map_or(0.0, |at| {
                if animate {
                    motion::smoothstep(motion::progress(at, now, EXIT))
                } else {
                    1.0
                }
            });
            let is_front = index == 0;
            let layer = depth.min(3.0) * (1.0 - expanded);
            let alpha = enter * (1.0 - exit) * visible * (1.0 - 0.13 * layer);
            let zoom = 1.0 - 0.045 * layer - if is_front { 0.0 } else { 0.025 * exit };
            let x = -width * (1.0 - enter) + if is_front { -width * exit } else { 5.0 * exit };
            let text_opacity = if is_front {
                1.0 - motion::smoothstep(depth / 0.22)
            } else if item.exit.is_none() && expanded > 0.0 {
                let separation = (depth - depth_at(index - 1)) * gap;
                motion::smoothstep((separation - CARD_HEIGHT) / GAP)
            } else {
                0.0
            };
            let badge = is_front.then_some(count).filter(|count| *count > 1);
            let interactive = item.exit.is_none() && text_opacity >= 0.85
                && (is_front || self.expanded.open);
            let card = toast_card(item, width, alpha, text_opacity, accent, badge, interactive);
            let card = dialog::slide_by(
                dialog::scale(card, zoom, Color::TRANSPARENT),
                Vector::new(x, 0.0),
            );
            cards = cards.push(container(card).padding(Padding {
                top: (total - CARD_HEIGHT - shift).max(0.0),
                ..Padding::ZERO
            }));
        }
        let contents: Element<'_, Message> = if total > height {
            super::scroll::vertical(cards, Length::Fixed(height), false)
                .anchor_bottom()
                .into()
        } else {
            cards.into()
        };
        let panel: Element<'_, Message> = if count > 0 {
            mouse_area(contents)
                .on_enter(Message::Toast(ToastMessage::Hover(true)))
                .on_exit(Message::Toast(ToastMessage::Hover(false)))
                .on_press(Message::Toast(ToastMessage::Toggle))
                .into()
        } else {
            contents
        };
        let overlay = container(panel)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Start)
            .align_y(Alignment::End)
            .padding(Padding {
                left: 18.0,
                bottom,
                ..Padding::ZERO
            });
        let mut layers = stack![Space::new(Length::Fill, Length::Fill)];
        if self.expanded.open {
            layers = layers.push(
                mouse_area(Space::new(Length::Fill, Length::Fill))
                    .on_press(Message::Toast(ToastMessage::Collapse)),
            );
        }
        layers.push(overlay).into()
    }
}

fn toast_card(
    item: &ToastItem,
    width: f32,
    alpha: f32,
    text_opacity: f32,
    accent: Color,
    count: Option<usize>,
    interactive: bool,
) -> Element<'_, Message> {
    let content_alpha = alpha * text_opacity;
    let dot_color = match item.kind {
        ToastKind::Info => accent,
        ToastKind::Success => SUCCESS,
        ToastKind::Warning => WARNING,
        ToastKind::Error => DANGER,
    };
    let dot = container(Space::new(7.0, 7.0)).style(move |_| container::Style {
        background: Some(
            Color {
                a: content_alpha,
                ..dot_color
            }
            .into(),
        ),
        border: Border::default().rounded(999.0),
        ..Default::default()
    });
    let label = text(&item.message).size(13).color(Color {
        a: content_alpha,
        ..TEXT_PRIMARY
    });
    let mut content = row![dot, label].spacing(10).align_y(Alignment::Center);
    if let Some(url) = item.action_url.as_ref() {
        content = content.push(
            button(text("查看").size(12).color(Color { a: content_alpha, ..accent }))
                .padding([2, 6])
                .style(crate::ui::theme::link_button_style)
                .on_press_maybe(interactive.then(|| Message::OpenExternalUrl(url.clone()))),
        );
    }
    let card = container(content)
        .width(width)
        .max_height(CARD_HEIGHT)
        .padding(Padding {
            left: 14.0,
            right: if count.is_some() { 26.0 } else { 14.0 },
            top: 9.0,
            bottom: 9.0,
        })
        .style(move |theme: &iced::Theme| {
            let color =
                super::appearance::mix(theme.palette().background, theme.palette().primary, 0.10);
            container::Style {
                background: Some(
                    Color {
                        a: 0.96 * alpha,
                        ..color
                    }
                    .into(),
                ),
                border: Border::default().rounded(14.0),
                shadow: Shadow {
                    color: Color::from_rgba(0.0, 0.0, 0.0, 0.18 * alpha),
                    offset: Vector::new(0.0, 4.0),
                    blur_radius: 10.0,
                },
                ..Default::default()
            }
        });
    let mut layers = stack![
        container(card)
            .width(width)
            .height(CARD_HEIGHT)
            .align_y(Alignment::End)
    ];
    if let Some(count) = count {
        let badge = container(text(count.to_string()).size(11).color(Color {
            a: alpha,
            ..Color::WHITE
        }))
        .center(18.0)
        .style(move |_| container::Style {
            background: Some(Color { a: alpha, ..DANGER }.into()),
            border: Border::default().rounded(999.0),
            ..Default::default()
        });
        layers = layers.push(
            container(badge)
                .width(width)
                .height(CARD_HEIGHT)
                .align_x(Alignment::End)
                .align_y(Alignment::End)
                .padding(Padding {
                    right: 4.0,
                    bottom: 24.0,
                    ..Padding::ZERO
                }),
        );
    }
    layers.into()
}

/// Normalize toast text: short, single-line, no trailing period
pub fn sanitize_toast_copy(raw: &str) -> String {
    raw.replace(['。', '\r', '\n'], " ")
        .trim()
        .trim_end_matches('.')
        .chars()
        .take(40)
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_queue_deduplicates_and_strips_periods() {
        let mut q = ToastQueue::default();
        q.push("连接失败。", ToastKind::Error, None);
        q.push("连接失败", ToastKind::Error, None);
        assert_eq!(q.count(), 1);
        assert_eq!(q.items[0].message, "连接失败");
    }

    #[test]
    fn expired_background_cards_stay_behind_the_front_until_removed() {
        let mut q = ToastQueue::default();
        for label in ["oldest", "second", "newest"] {
            q.push(label, ToastKind::Info, None);
        }
        let now = q.updated_at.unwrap() + LIFETIME;
        q.advance(now);
        assert!(q.items[0].exit.is_none());
        assert!(q.items.iter().skip(1).all(|item| item.exit == Some(now)));
        assert_eq!(q.items[0].message, "newest");
        q.advance(now + EXIT);
        assert_eq!(q.items.len(), 1);
        assert_eq!(q.items[0].exit, Some(now + EXIT));
        q.advance(now + 2 * EXIT);
        assert!(q.is_empty());
        assert!(q.updated_at.is_none());
    }

    #[test]
    fn approaching_expiry_never_promotes_a_dying_card() {
        let mut q = ToastQueue::default();
        q.push("will age out", ToastKind::Info, None);
        q.push("front", ToastKind::Info, None);
        q.items[0].remaining = Duration::ZERO;
        q.items[1].remaining = Duration::from_millis(80);
        let now = q.updated_at.unwrap();
        q.advance(now);
        assert_eq!(q.items[0].exit, Some(now));
        q.advance(now + Duration::from_millis(100));
        assert_eq!(q.items[1].exit, Some(now));
        q.advance(now + EXIT);
        assert!(q.is_empty());
    }

    #[test]
    fn actionable_and_important_notices_keep_their_reading_time_behind_the_stack() {
        let mut q = ToastQueue::default();
        q.push("action", ToastKind::Info, Some("https://example.com/".into()));
        for index in 0..LIMIT {
            q.push(format!("warning {index}"), ToastKind::Warning, None);
        }
        let now = q.updated_at.unwrap() + LIFETIME;
        q.advance(now);
        let action = q.items.iter().find(|item| item.message == "action").unwrap();
        assert_eq!(action.remaining, LIFETIME);
        assert!(action.exit.is_none());
    }

    #[test]
    fn stacking_caps_live_items_and_resumes_the_existing_timer() {
        let mut q = ToastQueue::default();
        for index in 0..LIMIT + 3 {
            q.push(format!("通知 {index}"), ToastKind::Info, None);
        }
        assert_eq!(q.count(), LIMIT);
        assert_eq!(q.items.front().unwrap().message, "通知 10");
        let now = Instant::now();
        q.hovered = true;
        let remaining = q.items.front().unwrap().remaining;
        q.advance(now + Duration::from_secs(8));
        assert_eq!(q.items.front().unwrap().remaining, remaining);
        q.hovered = false;
        q.advance(now + Duration::from_secs(9));
        assert_eq!(
            q.items.front().unwrap().remaining,
            remaining - Duration::from_secs(1)
        );
    }
}
