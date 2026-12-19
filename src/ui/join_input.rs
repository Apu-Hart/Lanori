use std::time::{Duration, Instant};

use super::motion;

const SLOT_DURATION: Duration = Duration::from_millis(290);
const ERROR_DURATION: Duration = Duration::from_millis(245);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JoinError {
    RoomClosed,
    Other(&'static str),
}

impl JoinError {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::RoomClosed => "房主已关闭房间",
            Self::Other(message) => message,
        }
    }
}

#[derive(Clone, Copy)]
struct SlotMotion {
    start: Instant,
    from: f32,
    entering: bool,
}

impl SlotMotion {
    fn scale(self, now: Instant) -> f32 {
        let t = motion::progress(self.start, now, SLOT_DURATION);
        let rebound = if self.entering {
            if t < 0.22 {
                -0.12 * (std::f32::consts::PI * t / 0.22).sin()
            } else {
                0.13 * (std::f32::consts::TAU * (t - 0.22) / 0.78).sin() * (1.0 - t).powf(0.7)
            }
        } else {
            -0.09 * (std::f32::consts::PI * t).sin()
        };
        1.0 + (self.from - 1.0) * (1.0 - t).powi(2) + rebound
    }
}

#[derive(Default)]
pub(super) struct JoinInput {
    slots: [Option<char>; 9],
    motions: [Option<SlotMotion>; 9],
    pub(super) focus: usize,
    focus_motion: Option<(Instant, f32)>,
    pub(super) selected: bool,
    pub(super) error: Option<JoinError>,
    error_since: Option<Instant>,
    pub(super) ready_since: Option<Instant>,
}

impl JoinInput {
    pub fn mark_invalid(&mut self, now: Instant, animate: bool) {
        if self.error != Some(JoinError::RoomClosed) {
            self.error = Some(JoinError::Other("邀请码格式不正确"));
        }
        self.error_since = animate.then_some(now);
    }

    pub fn error_offset(&self, now: Instant) -> f32 {
        self.error_since.map_or(0.0, |start| {
            let p = motion::progress(start, now, ERROR_DURATION);
            6.0 * (p * 5.0 * std::f32::consts::PI).sin() * (1.0 - p).powi(2)
        })
    }

    pub fn character(&self, index: usize) -> Option<char> {
        self.slots[index]
    }

    pub fn scale(&self, index: usize, now: Instant) -> f32 {
        self.motions[index].map_or(1.0, |motion| motion.scale(now))
    }

    pub fn complete(&self) -> bool {
        self.slots.iter().all(Option::is_some)
    }

    pub(super) fn can_submit(&self) -> bool {
        self.complete() && self.error != Some(JoinError::RoomClosed)
    }

    pub fn code(&self) -> String {
        let mut code = String::with_capacity(10);
        for (index, ch) in self.slots.iter().enumerate() {
            let Some(ch) = ch else { return String::new() };
            code.push(*ch);
            if index == 0 {
                code.push('/');
            }
        }
        code
    }

    pub fn focus_position(&self, now: Instant) -> f32 {
        let target = self.focus.min(8) as f32;
        self.focus_motion.map_or(target, |(start, from)| {
            let t = motion::progress(start, now, SLOT_DURATION);
            let spring =
                1.0 - (1.0 - t).powi(3) + (t * std::f32::consts::TAU).sin() * t * (1.0 - t) * 0.30;
            (from + (target - from) * spring).clamp(0.0, 8.0)
        })
    }

    fn apply(
        &mut self,
        next: [Option<char>; 9],
        changed: Option<usize>,
        now: Instant,
        animate: bool,
    ) {
        let was_complete = self.complete();
        if self.slots != next || self.error != Some(JoinError::RoomClosed) {
            self.error = None;
            self.error_since = None;
        }
        let feedback = changed
            .filter(|&index| animate && self.slots[index] != next[index])
            .map(|index| {
                (
                    index,
                    SlotMotion {
                        start: now,
                        from: self.scale(index, now),
                        entering: next[index].is_some(),
                    },
                )
            });
        self.slots = next;
        self.motions.fill(None);
        if let Some((index, feedback)) = feedback {
            self.motions[index] = Some(feedback);
        }
        if !self.complete() {
            self.ready_since = None;
        } else if !was_complete && animate {
            self.ready_since = Some(now);
        }
    }

    pub fn type_text(&mut self, text: &str, now: Instant, animate: bool) {
        let mut next = if self.selected { [None; 9] } else { self.slots };
        let mut index = if self.selected { 0 } else { self.focus };
        if index == self.slots.len() {
            return;
        }
        let mut typed = false;
        for ch in text.chars() {
            if !ch.is_ascii_alphanumeric() || (index == 0 && !ch.is_ascii_alphabetic()) {
                continue;
            }
            next[index] = Some(ch.to_ascii_uppercase());
            typed = true;
            index += 1;
            if index == self.slots.len() {
                break;
            }
        }
        if typed {
            self.selected = false;
            self.move_focus(index, now, animate);
            self.apply(next, Some(index - 1), now, animate);
        }
    }

    pub fn delete(&mut self, backwards: bool, now: Instant, animate: bool) {
        let mut next = self.slots;
        if self.selected {
            next = [None; 9];
            self.move_focus(0, now, animate);
            self.selected = false;
        } else {
            if backwards && next.get(self.focus).is_none_or(Option::is_none) {
                self.move_focus(self.focus.saturating_sub(1), now, animate);
            }
            if let Some(slot) = next.get_mut(self.focus) {
                *slot = None;
            }
        }
        self.apply(next, (self.focus < 9).then_some(self.focus), now, animate);
    }

    pub fn move_focus(&mut self, index: usize, now: Instant, animate: bool) {
        let next = index.min(self.slots.len());
        if next != self.focus {
            let from = self.focus_position(now);
            self.focus = next;
            self.focus_motion =
                (animate && (from - next.min(8) as f32).abs() > 0.001).then_some((now, from));
        }
        self.selected = false;
    }

    pub fn fill(&mut self, code: &str, now: Instant, animate: bool) {
        let mut next = [None; 9];
        for (slot, ch) in next.iter_mut().zip(code.chars()) {
            *slot = Some(ch);
        }
        self.move_focus(self.slots.len(), now, animate);
        self.apply(next, None, now, animate);
    }

    pub fn advance(&mut self, now: Instant) {
        if self
            .focus_motion
            .is_some_and(|(start, _)| now.saturating_duration_since(start) >= SLOT_DURATION)
        {
            self.focus_motion = None;
        }
        if self
            .error_since
            .is_some_and(|start| now.saturating_duration_since(start) >= ERROR_DURATION)
        {
            self.error_since = None;
        }
        for motion in &mut self.motions {
            if motion.is_some_and(|m| now.saturating_duration_since(m.start) >= SLOT_DURATION) {
                *motion = None;
            }
        }
        if self
            .ready_since
            .is_some_and(|start| now.saturating_duration_since(start) >= SLOT_DURATION)
        {
            self.ready_since = None;
        }
    }

    pub fn animating(&self) -> bool {
        self.focus_motion.is_some()
            || self.ready_since.is_some()
            || self.error_since.is_some()
            || self.motions.iter().any(Option::is_some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_submission_requires_a_complete_code_and_unlocks_after_editing() {
        let now = Instant::now();
        let mut input = JoinInput::default();
        assert!(!input.can_submit());
        input.fill("K7M2X9A4P", now, false);
        assert!(input.can_submit());

        input.error = Some(JoinError::Other("连接失败"));
        assert!(input.can_submit());

        input.error = Some(JoinError::RoomClosed);
        assert!(!input.can_submit());
        input.fill("K7M2X9A4P", now, false);
        input.mark_invalid(now, true);
        assert_eq!(input.error, Some(JoinError::RoomClosed));
        assert!(!input.can_submit());

        input.delete(true, now, false);
        assert_eq!(input.error, None);
        assert!(!input.can_submit());
        input.type_text("R", now, false);
        assert!(input.can_submit());
    }

    #[test]
    fn join_feedback_only_animates_the_latest_cell() {
        let mut input = JoinInput::default();
        let start = Instant::now();
        input.type_text("k", start, true);
        let second = start + Duration::from_millis(40);
        assert_ne!(input.scale(0, second), 1.0);
        let position = input.focus_position(second);
        input.type_text("8", second, true);
        assert_eq!(input.focus_position(second), position);
        let feedback = second + Duration::from_millis(40);
        assert_eq!(input.scale(0, feedback), 1.0);
        assert_ne!(input.scale(1, feedback), 1.0);
        assert_eq!(input.scale(2, feedback), 1.0);
    }
}
