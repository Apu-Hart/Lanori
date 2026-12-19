//! Stable navigation for a vertically growing list.

use crate::core::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Rail {
    range: Range,
    grabbed: Option<Range>,
    frame: Option<Instant>,
    last: Option<(f32, f32)>,
    reversing: bool,
}

impl Rail {
    pub(super) fn from_limits((start, end): (f32, f32)) -> Self {
        Self {
            range: Range {
                start,
                span: (end - start).max(0.0),
            },
            ..Self::default()
        }
    }

    pub(super) fn shift(&mut self, offset: f32) {
        self.range.start += offset;
        if let Some((position, _)) = &mut self.last {
            *position += offset;
        }
        if let Some(range) = &mut self.grabbed {
            range.start += offset;
        }
    }

    pub(super) fn follow(&mut self, offset: f32, viewport: f32, max: f32) {
        if self.grabbed.is_some() {
            return;
        }
        if self.range.span == 0.0 {
            self.range.span = local_span(offset, viewport, max);
        }
        self.range = self.range.following(offset, max);
    }

    pub(super) fn current(self, offset: f32, max: f32) -> Range {
        self.grabbed.unwrap_or(self.range).following(offset, max)
    }

    pub(super) fn grab(&mut self, offset: f32, max: f32) -> Range {
        let range = self.current(offset, max);
        self.grabbed = Some(range);
        self.frame = None;
        range
    }

    pub(super) fn grabbed(self) -> Option<Range> {
        self.grabbed
    }

    pub(super) fn release(&mut self, offset: f32, max: f32) {
        if let Some(range) = self.grabbed.take() {
            if let Some((previous, _)) = self.last.filter(|(previous, _)| offset != *previous) {
                self.reversing = offset < previous;
            }
            self.range = range.following(offset, max);
            self.last = Some((offset, self.range.progress(offset)));
        }
    }

    pub(super) fn advance(
        &mut self,
        offset: f32,
        viewport: f32,
        max: f32,
        animate: bool,
        now: Instant,
    ) -> bool {
        if self.grabbed.is_some() {
            return false;
        }
        self.follow(offset, viewport, max);
        let progress = self.range.progress(offset);
        let span = self.range.span;
        let mut target = local_span(offset, viewport, max);
        let (previous, last_progress) = self.last.unwrap_or((offset, progress));
        if offset != previous {
            self.reversing = offset < previous;
        }

        if target > span {
            // At rest, appending rows must preserve the handle position. While
            // moving forward, expansion may use the progress just earned.
            let floor = if offset > previous {
                last_progress.min(progress)
            } else {
                progress
            };
            if self.reversing && offset > 0.0 {
                target = span;
            } else {
                if floor > 0.0 {
                    target = target.min(offset / floor);
                }
                if progress < 1.0 {
                    target = target.min((max - offset) / (1.0 - progress));
                }
                target = target.max(span);
            }
        }
        if target == span {
            self.last = Some((offset, progress));
            self.frame = None;
            return false;
        }

        let elapsed = self.frame.map_or(Duration::from_millis(16), |frame| {
            now.saturating_duration_since(frame)
                .min(Duration::from_millis(50))
        });
        let step = if animate {
            1.0 - (-22.0 * elapsed.as_secs_f32()).exp()
        } else {
            1.0
        };
        let next = span + (target - span) * step;
        let remaining = (Range {
            start: 0.0,
            span: target,
        }
        .thumb_height(viewport, viewport)
            - Range {
                start: 0.0,
                span: next,
            }
            .thumb_height(viewport, viewport))
        .abs();
        let moving = remaining > 0.20;
        self.frame = moving.then_some(now);
        self.range = Range::at_progress(offset, progress, if moving { next } else { target }, max);
        self.last = Some((offset, self.range.progress(offset)));
        moving
    }
}

fn local_span(offset: f32, viewport: f32, max: f32) -> f32 {
    max.min((viewport * (viewport + 4.0 * offset)).sqrt())
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Range {
    start: f32,
    span: f32,
}

impl Range {
    pub(super) fn limits(self) -> (f32, f32) {
        (self.start, self.start + self.span)
    }

    pub(super) fn thumb_height(self, track: f32, viewport: f32) -> f32 {
        let proportional = track * viewport / (viewport + self.span);
        proportional.clamp(18.0_f32.min(track * 0.5), track * 0.98)
    }

    fn following(self, offset: f32, max: f32) -> Self {
        let span = self.span.min(max);
        let start = self
            .start
            .clamp(offset - span, offset)
            .clamp(0.0, max - span);
        Self { start, span }
    }

    fn at_progress(offset: f32, progress: f32, span: f32, max: f32) -> Self {
        let start = (offset - progress * span).clamp(0.0, max - span);
        Self { start, span }
    }

    pub(super) fn progress(self, offset: f32) -> f32 {
        if self.span == 0.0 || offset <= self.start {
            0.0
        } else if offset >= self.start + self.span {
            1.0
        } else {
            (offset - self.start) / self.span
        }
    }

    pub(super) fn position(self, progress: f32, max: f32) -> f32 {
        (self.start + progress * self.span).clamp(0.0, max)
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Instant, Rail};

    #[test]
    fn growth_at_the_old_end_waits_for_forward_scroll() {
        let mut rail = Rail::default();
        let now = Instant::now();
        rail.follow(600.0, 400.0, 600.0);
        assert!(!rail.advance(600.0, 400.0, 1600.0, true, now));
        assert_eq!(rail.current(600.0, 1600.0).limits(), (0.0, 600.0));

        assert!(rail.advance(1000.0, 400.0, 1600.0, true, now));
        let growing = rail.current(1000.0, 1600.0);
        assert_eq!(growing.progress(1000.0), 1.0);
        assert!((0.0..400.0).contains(&growing.limits().0));
        for frame in 1..=30 {
            rail.advance(
                1000.0,
                400.0,
                1600.0,
                true,
                now + Duration::from_millis(16 * frame),
            );
        }
        let grown = rail.current(1000.0, 1600.0);
        assert_eq!(grown.limits(), (0.0, 1000.0));
        assert!(growing.thumb_height(400.0, 400.0) > grown.thumb_height(400.0, 400.0));
    }

    #[test]
    fn append_during_drag_keeps_the_input_range_and_visual_length() {
        let mut rail = Rail::default();
        rail.follow(600.0, 400.0, 600.0);
        let grabbed = rail.grab(600.0, 600.0);

        assert!(!rail.advance(600.0, 400.0, 1600.0, true, Instant::now()));
        let forward = grabbed.position(1.25, 1600.0);
        assert_eq!(forward, 750.0);
        let dragged = rail.current(forward, 1600.0);
        assert_eq!(dragged.limits(), (150.0, 750.0));
        assert_eq!(
            dragged.thumb_height(400.0, 400.0),
            grabbed.thumb_height(400.0, 400.0)
        );
        rail.release(forward, 1600.0);
        assert_eq!(rail.current(forward, 1600.0).limits(), dragged.limits());
    }

    #[test]
    fn append_at_an_interior_offset_shortens_the_thumb_without_reversing() {
        let mut rail = Rail::from_limits((2000.0, 2400.0));
        let offset = 2200.0;
        let initial = rail.current(offset, 7000.0);
        let initial_height = initial.thumb_height(400.0, 400.0);
        let now = Instant::now();
        let mut prior_top = 0.5 * (400.0 - initial_height);
        for frame in 0..30 {
            rail.advance(
                offset,
                400.0,
                9400.0,
                true,
                now + Duration::from_millis(16 * frame),
            );
            let range = rail.current(offset, 9400.0);
            let top = range.progress(offset) * (400.0 - range.thumb_height(400.0, 400.0));
            assert!(top + 0.001 >= prior_top);
            prior_top = top;
        }
        let final_height = rail.current(offset, 9400.0).thumb_height(400.0, 400.0);
        assert!(final_height < initial_height);
    }

    #[test]
    fn returning_to_the_top_restores_the_thumb_with_more_rows_loaded() {
        let mut rail = Rail::default();
        let now = Instant::now();
        let viewport = 400.0;
        rail.advance(0.0, viewport, 600.0, true, now);
        let top_height = rail.current(0.0, 600.0).thumb_height(viewport, viewport);

        let mut previous_height = top_height;
        for frame in 1..=30 {
            let offset = frame as f32 * 30.0;
            rail.advance(
                offset,
                viewport,
                1800.0,
                true,
                now + Duration::from_millis(16 * frame),
            );
            let height = rail
                .current(offset, 1800.0)
                .thumb_height(viewport, viewport);
            assert!(height <= previous_height + 0.001);
            previous_height = height;
        }
        assert!(previous_height < top_height);

        for frame in 31..=90 {
            let offset = (900.0 - (frame - 30) as f32 * 30.0).max(0.0);
            rail.advance(
                offset,
                viewport,
                1800.0,
                true,
                now + Duration::from_millis(16 * frame),
            );
            let height = rail
                .current(offset, 1800.0)
                .thumb_height(viewport, viewport);
            assert!(height >= previous_height - 0.001);
            previous_height = height;
        }
        assert!((previous_height - top_height).abs() < 0.01);
    }

    #[test]
    fn reverse_and_shrink_keep_the_real_offset_inside_the_range() {
        let mut rail = Rail::default();
        rail.follow(1600.0, 400.0, 1600.0);
        assert_eq!(rail.current(100.0, 1600.0).position(0.0, 1600.0), 0.0);
        let end = rail.current(200.0, 200.0);
        assert_eq!(end.limits(), (0.0, 200.0));
        assert_eq!(end.progress(200.0), 1.0);
    }

    #[test]
    fn distant_ranges_keep_an_accessible_thumb_and_a_real_bottom() {
        let mut rail = Rail::default();
        rail.follow(100_000.0, 400.0, 100_000.0);
        let end = rail.current(100_000.0, 100_000.0);
        assert_eq!(end.progress(100_000.0), 1.0);
        assert_eq!(end.thumb_height(400.0, 400.0), 18.0);
        assert_eq!(end.position(1.0, 100_000.0), 100_000.0);
    }
}
