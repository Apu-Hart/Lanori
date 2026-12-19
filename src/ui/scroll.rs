use iced::widget::scrollable::{Direction, Scrollable, Scrollbar};
use iced::widget::container;
use iced::{Element, Length, Padding};

pub(super) fn vertical<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    height: Length,
    animate: bool,
) -> Scrollable<'a, Message> {
    Scrollable::with_direction(
        container(content).padding(Padding { right: 16.0, ..Padding::ZERO }),
        Direction::Vertical(Scrollbar::new().width(12).scroller_width(4).margin(2)),
    )
    .height(height)
    .damped_scroll(animate)
    .style(super::theme::glass_scrollable_style)
}
