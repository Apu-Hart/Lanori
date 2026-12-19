use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Spring {
    pub open: bool,
    pub position: f32,
    velocity: f32,
    pub frame: Option<Instant>,
}

impl Spring {
    pub fn set(&mut self, open: bool, animate: bool) {
        self.open = open;
        if animate {
            self.frame = Some(Instant::now());
        } else {
            self.position = f32::from(open);
            self.velocity = 0.0;
            self.frame = None;
        }
    }

    pub fn advance(&mut self, now: Instant) {
        let Some(last) = self.frame.replace(now) else {
            self.frame = None;
            return;
        };
        let target = f32::from(self.open);
        let mut remaining = now.saturating_duration_since(last).as_secs_f32().min(0.045);
        while remaining > 0.0 {
            let dt = remaining.min(0.008);
            self.velocity += (310.0 * (target - self.position) - 27.0 * self.velocity) * dt;
            self.position += self.velocity * dt;
            remaining -= dt;
        }
        if (self.position - target).abs() < 0.004 && self.velocity.abs() < 0.05 {
            self.position = target;
            self.velocity = 0.0;
            self.frame = None;
        }
    }
}

pub(super) fn menu_capsule(progress: f32, width: f32, height: f32) -> (f32, f32) {
    let reveal = smoothstep(progress / 0.45);
    let extend = smoothstep((progress - 0.40) / 0.60);
    (
        (26.0 + (width - 26.0) * extend) * reveal,
        (18.0 + (height - 18.0) * progress) * reveal,
    )
}

pub fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub fn ease_out(value: f32) -> f32 {
    1.0 - (1.0 - value.clamp(0.0, 1.0)).powi(3)
}

pub fn progress(started: Instant, now: Instant, duration: Duration) -> f32 {
    (now.saturating_duration_since(started).as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0)
}

pub fn approach(current: f32, target: f32, dt: f32, speed: f32) -> f32 {
    let value = current + (target - current) * (1.0 - (-speed * dt).exp());
    if (value - target).abs() < 0.006 {
        target
    } else {
        value
    }
}

pub(super) fn oscillation(progress: f32) -> f32 {
    (progress * 3.0 * std::f32::consts::PI).sin() * (1.0 - progress).powi(2)
}
