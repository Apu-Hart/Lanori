use std::{
    sync::{LazyLock, OnceLock},
    time::{Duration, Instant},
};

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("ET_TERRACOTTA_ADAPTIVE_PATHS").as_deref() == Ok("1"))
}

struct Params {
    switch_cooldown: Duration,
    min_margin_us: u64,
    check_interval: Duration,
    loss_weight_us: u64,
    queued_weight_us: u64,
    timeout_weight_us: u64,
    max_sample_age_ms: u64,
}

// Defaults follow the .11 tuning; each knob is overridable from the environment
// so lab runs can sweep them without rebuilding the core.
static PARAMS: LazyLock<Params> = LazyLock::new(|| {
    fn parse_num(key: &str, default: u64) -> u64 {
        std::env::var(key)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(default)
    }
    Params {
        switch_cooldown: Duration::from_millis(parse_num("ET_TERRACOTTA_SWITCH_COOLDOWN_MS", 12_000)),
        min_margin_us: parse_num("ET_TERRACOTTA_MIN_MARGIN_US", 20_000),
        check_interval: Duration::from_millis(parse_num("ET_TERRACOTTA_CHECK_INTERVAL_MS", 2_000).max(200)),
        loss_weight_us: parse_num("ET_TERRACOTTA_LOSS_WEIGHT_US", 1_500),
        queued_weight_us: parse_num("ET_TERRACOTTA_QUEUE_WEIGHT_US", 2_000),
        timeout_weight_us: parse_num("ET_TERRACOTTA_TIMEOUT_WEIGHT_US", 25_000),
        max_sample_age_ms: parse_num("ET_TERRACOTTA_MAX_SAMPLE_AGE_MS", 12_000),
    }
});

fn switch_cooldown() -> Duration {
    PARAMS.switch_cooldown
}

pub(super) fn check_interval() -> Duration {
    PARAMS.check_interval
}

#[derive(Clone, Copy)]
pub(super) struct Quality {
    pub rtt_us: u64,
    pub jitter_us: u64,
    pub loss_percent: u32,
    pub queued_packets: usize,
    pub probe_count: u32,
    pub consecutive_timeouts: u32,
    pub sample_age_ms: u64,
    pub rx_stalled: bool,
}

impl Quality {
    pub fn is_unreachable(self) -> bool {
        self.consecutive_timeouts >= 3
            || (self.consecutive_timeouts >= 2 && self.rx_stalled)
    }

    pub fn is_fresh(self) -> bool {
        self.sample_age_ms <= PARAMS.max_sample_age_ms
    }

    // Two window samples already form a mean; waiting for three here delays
    // challenger nomination past the slow idle ping backoff (the guard loop
    // can only evaluate the conn best_live_conn hands it).
    pub fn rank(self) -> (bool, bool, bool, u64) {
        (
            self.is_unreachable(),
            self.probe_count < 2,
            !self.is_fresh(),
            self.score(),
        )
    }

    pub fn score(self) -> u64 {
        self.rtt_us
            + self.jitter_us
            + u64::from(self.loss_percent.min(100)) * PARAMS.loss_weight_us
            + self.queued_packets as u64 * PARAMS.queued_weight_us
            + u64::from(self.consecutive_timeouts) * PARAMS.timeout_weight_us
    }
}

#[derive(Default)]
pub(super) struct Selection<Id> {
    challenger: Option<(Id, u32, u8)>,
    last_switch: Option<Instant>,
    validated: bool,
    pub last_reason: Option<SwitchReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum SwitchReason {
    PathClosed = 1,
    ProbeTimeout = 2,
    Quality = 3,
    Initial = 4,
}

impl<Id: Copy + Eq> Selection<Id> {
    pub fn consider(
        &mut self,
        now: Instant,
        current: Option<Quality>,
        challenger: (Id, Quality),
    ) -> Option<SwitchReason> {
        let (id, alternative) = challenger;
        let Some(current) = current else {
            // No usable default yet. Pick the first conn that carries probe
            // evidence instead of letting the conn-id tiebreak decide, and
            // record the choice without arming the quality cooldown: this is
            // initialization, not a measured-quality decision.
            let (unreachable, unmeasured, stale, _) = alternative.rank();
            if unreachable || unmeasured || stale {
                return None;
            }
            self.challenger = None;
            self.validated = true;
            self.last_reason = Some(SwitchReason::Initial);
            return Some(SwitchReason::Initial);
        };

        if alternative.is_unreachable() || !alternative.is_fresh() {
            self.challenger = None;
            return None;
        }
        let (current_unreachable, _, _, current_score) = current.rank();
        if current_unreachable {
            // Emergency: the current path has stopped answering. One fresh
            // answered probe proves the challenger tunnel is alive right now,
            // which beats a dead default no matter how thin its window is.
            if alternative.probe_count >= 1 {
                return self.switch(now, SwitchReason::ProbeTimeout);
            }
            self.challenger = None;
            return None;
        }
        // A blind-picked default conn has no evidence behind it at all, so the
        // correction below accepts the first two window samples on either side
        // instead of the full three-sample bar; after the first validated
        // switch the normal bar applies again.
        let min_samples = if self.validated { 3 } else { 2 };
        if alternative.probe_count < min_samples {
            self.challenger = None;
            return None;
        }
        let score = alternative.score();
        if current.probe_count < min_samples {
            // The default conn was picked before any probe came back, so its
            // score reads as 0 and would beat every measured challenger on
            // margin. Evidence on the challenger alone does not make it the
            // better path, though: wait a probe cycle or two for the current
            // conn to measure up (or trip the timeout rank) instead of
            // jumping to whichever conn happened to answer first.
            self.challenger = None;
            return None;
        }
        if self.last_switch.is_some_and(|last| now.duration_since(last) < switch_cooldown())
            || current_score.saturating_sub(score) < self.min_margin(score)
        {
            self.challenger = None;
            return None;
        }

        // The running conn was never chosen on evidence (blind pick at first
        // send, or a guard-loop initialization). One measured comparison at
        // the relaxed two-sample bar is enough to correct it — the full bar
        // would push the fix past half of a short game phase. Valid switches
        // arm the cooldown like any other, so this only accelerates the first
        // correction.
        if !self.validated {
            return self.switch(now, SwitchReason::Initial);
        }

        let observations = match self.challenger {
            Some((previous, sequence, _)) if previous == id && sequence == alternative.probe_count => {
                return None;
            }
            Some((previous, _, count)) if previous == id => count + 1,
            _ => 1,
        };
        if observations >= 3 {
            return self.switch(now, SwitchReason::Quality);
        }
        self.challenger = Some((id, alternative.probe_count, observations));
        None
    }

    pub fn clear(&mut self) {
        self.challenger = None;
    }

    pub fn on_path_closed(&mut self) -> SwitchReason {
        self.challenger = None;
        self.last_reason = Some(SwitchReason::PathClosed);
        SwitchReason::PathClosed
    }

    fn min_margin(&self, challenger_score: u64) -> u64 {
        // Hysteresis must scale with the path we would move TO, not the one we
        // are on: a margin derived from the current score grows as the current
        // path degrades and pins traffic to a failing link (observed in the lab
        // as a whole 16s phase stuck at ~950ms because 23.6ms of measured
        // improvement fell 0.2ms short of a 23.8ms self-inflated margin).
        PARAMS.min_margin_us.max(challenger_score / 4)
    }

    fn switch(&mut self, now: Instant, reason: SwitchReason) -> Option<SwitchReason> {
        self.challenger = None;
        self.last_switch = Some(now);
        self.last_reason = Some(reason);
        self.validated = true;
        Some(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured(rtt_us: u64, probe_count: u32) -> Quality {
        Quality {
            rtt_us,
            jitter_us: 0,
            loss_percent: 0,
            queued_packets: 0,
            probe_count,
            consecutive_timeouts: 0,
            sample_age_ms: if probe_count > 0 { 0 } else { u64::MAX },
            rx_stalled: false,
        }
    }

    #[test]
    fn switches_only_after_three_fresh_samples_and_respects_cooldown() {
        let mut selection = Selection::<u16>::default();
        let start = Instant::now();
        // Evidence-backed initialization leaves no cooldown behind.
        assert_eq!(selection.consider(start, None, (1, measured(150_000, 4))), Some(SwitchReason::Initial));
        let current = measured(150_000, 20);
        let later = start + Duration::from_secs(30);
        assert_eq!(selection.consider(later, Some(current), (2, measured(0, 0))), None);
        for sample in [3, 3, 4] {
            assert_eq!(selection.consider(later, Some(current), (2, measured(40_000, sample))), None);
        }
        assert_eq!(
            selection.consider(later, Some(current), (2, measured(40_000, 5))),
            Some(SwitchReason::Quality)
        );
        for sample in 6..10 {
            assert_eq!(
                selection.consider(later + Duration::from_secs(2), Some(current), (1, measured(10_000, sample))),
                None
            );
        }
    }

    #[test]
    fn recovers_a_dead_path_inside_cooldown() {
        let mut selection = Selection::<u16>::default();
        let now = Instant::now();
        assert_eq!(selection.consider(now, None, (2, measured(100_000, 4))), Some(SwitchReason::Initial));
        let mut failed = measured(100_000, 10);
        failed.consecutive_timeouts = 3;
        assert_eq!(selection.consider(now, Some(failed), (3, measured(0, 0))), None);
        assert_eq!(
            selection.consider(now, Some(failed), (3, measured(250_000, 8))),
            Some(SwitchReason::ProbeTimeout)
        );
    }

    #[test]
    fn initialization_takes_a_measured_conn_without_arming_cooldown() {
        let mut selection = Selection::<u16>::default();
        let now = Instant::now();
        // First tick: conn exists but no probe evidence yet — wait.
        assert_eq!(selection.consider(now, None, (2, measured(100_000, 0))), None);
        // A single window sample can be a warm-up artifact; keep waiting.
        assert_eq!(selection.consider(now, None, (2, measured(100_000, 1))), None);
        // Once evidence arrives, initialize on the measured conn. The choice
        // is evidence-backed, so it counts as validated.
        assert_eq!(selection.consider(now, None, (2, measured(100_000, 2))), Some(SwitchReason::Initial));
        // A clearly better conn is still taken on the next guard tick once it
        // has three samples, with no cooldown in the way.
        let current = measured(150_000, 20);
        for sample in [3, 3, 4] {
            assert_eq!(selection.consider(now, Some(current), (2, measured(10_000, sample))), None);
        }
        assert_eq!(
            selection.consider(now, Some(current), (2, measured(10_000, 5))),
            Some(SwitchReason::Quality)
        );
    }

    #[test]
    fn blind_pick_is_corrected_on_the_first_measured_comparison() {
        let mut selection = Selection::<u16>::default();
        let now = Instant::now();
        // select_conn pinned the fast conn at zero evidence; the guard loop
        // sees it measured while the alternative carries evidence. Both are
        // unmeasured from the guard's perspective until their own probes
        // return, so the first tick below mirrors the real sequence: the
        // pinned conn's quality is live (probe_count >= 3) because its pings
        // kept flowing.
        let pinned = measured(150_000, 6);
        let fast = measured(40_000, 4);
        // Margin gate applies, but the three-observation wait is waived.
        assert_eq!(selection.consider(now, Some(pinned), (2, fast)), Some(SwitchReason::Initial));
        // After the correction the state is validated: the cooldown applies,
        // and once it expires, further changes again need three fresh
        // observations.
        let later = now + Duration::from_secs(2);
        assert_eq!(selection.consider(later, Some(fast), (1, measured(20_000, 5))), None);
        let settled = now + Duration::from_secs(13);
        // Cooldown has expired. Fresh challenger needs three distinct
        // probe_count observations before Quality fires.
        assert_eq!(selection.consider(settled, Some(fast), (1, measured(20_000, 5))), None);
        assert_eq!(selection.consider(settled, Some(fast), (1, measured(20_000, 6))), None);
        assert_eq!(selection.consider(settled, Some(fast), (1, measured(20_000, 6))), None);
        assert_eq!(selection.consider(settled, Some(fast), (1, measured(20_000, 7))), Some(SwitchReason::Quality));
    }

    #[test]
    fn initialization_is_unmeasured_agnostic_between_conns() {
        // Guard loop calls consider per candidate; a second conn without
        // evidence must not overwrite a recorded Initial reason.
        let mut selection = Selection::<u16>::default();
        let now = Instant::now();
        assert_eq!(selection.consider(now, None, (2, measured(100_000, 3))), Some(SwitchReason::Initial));
        assert_eq!(selection.consider(now, None, (3, measured(50_000, 0))), None);
        assert_eq!(selection.last_reason, Some(SwitchReason::Initial));
    }

    #[test]
    fn a_lone_answered_probe_rescues_traffic_from_a_dead_path() {
        // udp_down shape: the selected path stopped answering entirely and the
        // only alternative just came up (one successful probe). The three-
        // sample quality bar must not stand between live traffic and a dead
        // default for seconds; liveness alone is the switch criterion here.
        let mut selection = Selection::<u16>::default();
        let now = Instant::now();
        assert_eq!(selection.consider(now, None, (1, measured(90_000, 4))), Some(SwitchReason::Initial));
        let mut dead = measured(90_000, 12);
        dead.consecutive_timeouts = 4;
        // One answered probe on the challenger is enough.
        assert_eq!(
            selection.consider(now, Some(dead), (2, measured(60_000, 1))),
            Some(SwitchReason::ProbeTimeout)
        );
        // Zero evidence still waits: a tunnel that has never answered might be
        // as dead as the default.
        let mut selection2 = Selection::<u16>::default();
        assert_eq!(selection2.consider(now, None, (1, measured(90_000, 4))), Some(SwitchReason::Initial));
        assert_eq!(selection2.consider(now, Some(dead), (2, measured(60_000, 0))), None);
    }

    #[test]
    fn margin_does_not_grow_with_the_current_paths_own_degradation() {
        // Lab case from the 14% loss + 95ms delay phase: the impaired UDP
        // reached score 95.1ms while the healthy TCP stayed at 71.5ms, a
        // 23.6ms improvement that the old margin (max(20ms, current/4) =
        // 23.8ms) blocked for the entire 16s phase. The margin anchors on the
        // challenger, so 20ms applies here and the switch fires.
        let mut selection = Selection::<u16>::default();
        let start = Instant::now();
        assert_eq!(selection.consider(start, None, (1, measured(60_000, 5))), Some(SwitchReason::Initial));
        let degraded = measured(95_100, 30);
        let later = start + Duration::from_secs(30);
        for sample in 31..33 {
            assert_eq!(selection.consider(later, Some(degraded), (2, measured(71_500, sample))), None);
        }
        assert_eq!(
            selection.consider(later, Some(degraded), (2, measured(71_500, 33))),
            Some(SwitchReason::Quality)
        );
    }

    #[test]
    fn blind_pick_correction_needs_only_two_samples_per_side() {
        // select_conn pinned a conn with zero evidence; by the first guard
        // comparison both sides carry two window samples. One sample can be a
        // warm-up artifact, but two already form a window mean, and waiting
        // for the third pushes the correction past the slow ping backoff.
        let mut selection = Selection::<u16>::default();
        let now = Instant::now();
        let pinned = measured(80_000, 2);
        let fast = measured(30_000, 2);
        assert_eq!(selection.consider(now, Some(pinned), (2, fast)), Some(SwitchReason::Initial));
    }

    #[test]
    fn stalled_path_triggers_fast_failover_after_two_timeouts() {
        let mut selection = Selection::<u16>::default();
        let now = Instant::now();
        assert_eq!(selection.consider(now, None, (1, measured(40_000, 4))), Some(SwitchReason::Initial));

        let mut single_timeout = measured(40_000, 10);
        single_timeout.consecutive_timeouts = 1;
        single_timeout.rx_stalled = true;
        assert_eq!(selection.consider(now, Some(single_timeout), (2, measured(80_000, 3))), None);

        let mut live_two_timeouts = measured(40_000, 10);
        live_two_timeouts.consecutive_timeouts = 2;
        live_two_timeouts.rx_stalled = false;
        assert_eq!(selection.consider(now, Some(live_two_timeouts), (2, measured(80_000, 3))), None);

        let mut stalled_two_timeouts = measured(40_000, 10);
        stalled_two_timeouts.consecutive_timeouts = 2;
        stalled_two_timeouts.rx_stalled = true;
        assert_eq!(
            selection.consider(now, Some(stalled_two_timeouts), (2, measured(80_000, 1))),
            Some(SwitchReason::ProbeTimeout)
        );
    }

    #[test]
    fn stale_challenger_is_rejected_for_quality_and_emergency_switch() {
        let mut selection = Selection::<u16>::default();
        let start = Instant::now();
        assert_eq!(selection.consider(start, None, (1, measured(150_000, 4))), Some(SwitchReason::Initial));

        let mut stale = measured(20_000, 5);
        stale.sample_age_ms = PARAMS.max_sample_age_ms + 1_000;
        let later = start + Duration::from_secs(30);
        assert_eq!(selection.consider(later, Some(measured(150_000, 20)), (2, stale)), None);

        let mut dead = measured(150_000, 20);
        dead.consecutive_timeouts = 3;
        dead.rx_stalled = true;
        assert_eq!(selection.consider(later, Some(dead), (2, stale)), None);
    }
}
