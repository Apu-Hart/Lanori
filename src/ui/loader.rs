use iced::widget::canvas;
use iced::{Color, Element, Point, Rectangle, Size, Theme, mouse};
use std::time::Instant;

pub(super) fn view<Message: 'static>(animate: bool) -> Element<'static, Message> {
    canvas::Canvas::new(Blocks { animate }).width(104).height(61).into()
}

struct Blocks {
    animate: bool,
}

impl<Message> canvas::Program<Message> for Blocks {
    type State = ();

    fn draw(
        &self,
        _: &Self::State,
        renderer: &iced::Renderer,
        _: &Theme,
        bounds: Rectangle,
        _: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        static CLOCK: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
        let elapsed = CLOCK.elapsed().as_secs_f32();
        let cycle = elapsed.rem_euclid(1.60);
        for (index, (x, y)) in [(54.0, 23.0), (39.0, 32.0), (69.0, 32.0)].into_iter().enumerate() {
            let delay = index as f32 * 0.105;
            let settle = super::motion::smoothstep((cycle - delay) / 0.30);
            let split = super::motion::smoothstep((cycle - 1.09 - delay) / 0.29);
            let opacity = if self.animate { settle * (1.0 - split) } else { 1.0 };
            if opacity <= 0.0 {
                continue;
            }
            let y = if self.animate {
                y - 20.0 * (1.0 - settle) + 7.0 * split
            } else {
                y
            };
            let top = Point::new(x, y - 8.0);
            let left = Point::new(x - 15.0, y);
            let right = Point::new(x + 15.0, y);
            let front = Point::new(x, y + 8.0);
            let face = |points: [Point; 4]| canvas::Path::new(|path| {
                path.move_to(points[0]);
                for point in &points[1..] {
                    path.line_to(*point);
                }
                path.close();
            });
            let below = |p: Point| Point::new(p.x, p.y + 12.0);
            let tint = |r, g, b| Color::from_rgba(r, g, b, opacity);
            frame.fill(&face([top, right, front, left]),
                if index == 0 { tint(0.60, 0.76, 0.44) } else { tint(0.50, 0.68, 0.35) });
            frame.fill(&face([left, front, below(front), below(left)]), tint(0.47, 0.33, 0.24));
            frame.fill(&face([front, right, below(right), below(front)]), tint(0.35, 0.25, 0.20));
            for (dx, dy) in [(-6.0, 0.0), (3.0, -3.0), (5.5, 1.0)] {
                frame.fill_rectangle(Point::new(x + dx, y + dy), Size::new(2.7, 1.4), tint(0.73, 0.82, 0.53));
            }
        }
        vec![frame.into_geometry()]
    }
}
