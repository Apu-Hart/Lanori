use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use tokio::sync::Notify;

use crate::{
    common::PeerId,
    proto::api::instance::RelayStatusResponse,
    tunnel::packet_def::ZCPacket,
};

use super::adaptive_paths;

pub type FlowKey = (PeerId, PeerId);

fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    // Always >= 1 so `last_local_activity_ms == 0` unambiguously means "never active",
    // preventing false-idle flakes when a process records traffic within its first millisecond.
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    Unauthorized,
    FlowLimit,
    QueueOverflow,
    Expired,
    RateLimit,
}

pub enum SubmitResult {
    SendNow(ZCPacket),
    Queued,
    Dropped(DropReason),
}

#[derive(Clone, Debug)]
pub struct RelayConfig {
    pub rate_limit_bps: u64,
    pub max_queue_packets: usize,
    pub max_packets_per_flow: usize,
    pub max_queue_bytes: usize,
    pub max_queue_wait: Duration,
    pub max_active_flows: usize,
    pub max_pps: u64,
}

impl RelayConfig {
    pub fn from_env() -> Self {
        fn env_u64(key: &str, default: u64) -> u64 {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(default)
        }
        let rate_mib = std::env::var("ET_TERRACOTTA_RELAY_RATE_MBPS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(8.0)
            .max(0.0);
        let rate_limit_bps = (rate_mib * 1024.0 * 1024.0) as u64;
        Self {
            rate_limit_bps,
            max_queue_packets: env_u64("ET_TERRACOTTA_RELAY_MAX_QUEUE_PACKETS", 256).max(8) as usize,
            max_packets_per_flow: env_u64("ET_TERRACOTTA_RELAY_MAX_FLOW_PACKETS", 48).max(4) as usize,
            max_queue_bytes: env_u64("ET_TERRACOTTA_RELAY_MAX_QUEUE_BYTES", 512 * 1024).max(16 * 1024)
                as usize,
            max_queue_wait: Duration::from_millis(
                env_u64("ET_TERRACOTTA_RELAY_MAX_QUEUE_MS", 120).clamp(20, 2000),
            ),
            max_active_flows: env_u64("ET_TERRACOTTA_RELAY_MAX_FLOWS", 64).max(4) as usize,
            max_pps: env_u64("ET_TERRACOTTA_RELAY_MAX_PPS", 8000),
        }
    }

    fn burst_bytes(&self) -> u64 {
        if self.rate_limit_bps == 0 {
            return 0;
        }
        (self.rate_limit_bps / 2).clamp(32 * 1024, 2 * 1024 * 1024)
    }
}

pub struct QueuedRelayPacket {
    pub packet: ZCPacket,
    pub from_peer_id: PeerId,
    pub to_peer_id: PeerId,
    pub len: usize,
    pub enqueued_at: Instant,
}

struct FlowQueue {
    packets: VecDeque<QueuedRelayPacket>,
    bytes: usize,
    deficit: usize,
}

impl FlowQueue {
    fn new() -> Self {
        Self {
            packets: VecDeque::new(),
            bytes: 0,
            deficit: 0,
        }
    }
}

struct SchedulerState {
    config: RelayConfig,
    tokens: f64,
    last_refill: Instant,
    pps_window_start: Instant,
    pps_count: u64,

    flows: HashMap<FlowKey, FlowQueue>,
    active_ring: VecDeque<FlowKey>,
    total_packets: usize,
    total_bytes: usize,

    admitted_packets: u64,
    fast_path_packets: u64,
    enqueued_packets: u64,
    paced_packets: u64,
    sent_packets: u64,
    send_failed_packets: u64,
    rate_limited_events: u64,
    queue_overflow_drops: u64,
    expired_drops: u64,
    unauthorized_drops: u64,
    flow_limit_drops: u64,
    local_priority_yields: u64,
    wait_samples: u64,
    total_wait_us: u64,
    max_queue_wait_us: u64,

    // Recent drop window for congestion feedback.
    recent_window_start: Instant,
    recent_submitted: u64,
    recent_dropped: u64,
    congestion_level: u32,
    load_penalty_ms: u32,
    smoothed_effective_rate_bps: f64,
    last_local_saturation_penalty_ms: u32,
}

impl SchedulerState {
    fn new(config: RelayConfig) -> Self {
        let burst = config.burst_bytes() as f64;
        let initial_rate = config.rate_limit_bps as f64;
        let now = Instant::now();
        Self {
            config,
            tokens: burst,
            last_refill: now,
            pps_window_start: now,
            pps_count: 0,
            flows: HashMap::new(),
            active_ring: VecDeque::new(),
            total_packets: 0,
            total_bytes: 0,
            admitted_packets: 0,
            fast_path_packets: 0,
            enqueued_packets: 0,
            paced_packets: 0,
            sent_packets: 0,
            send_failed_packets: 0,
            rate_limited_events: 0,
            queue_overflow_drops: 0,
            expired_drops: 0,
            unauthorized_drops: 0,
            flow_limit_drops: 0,
            local_priority_yields: 0,
            wait_samples: 0,
            total_wait_us: 0,
            max_queue_wait_us: 0,
            recent_window_start: now,
            recent_submitted: 0,
            recent_dropped: 0,
            congestion_level: 0,
            load_penalty_ms: 0,
            smoothed_effective_rate_bps: initial_rate,
            last_local_saturation_penalty_ms: 0,
        }
    }

    fn target_effective_rate_bps(&self, local_active: bool, local_rate_bps: u64) -> (u64, u32) {
        let base = self.config.rate_limit_bps;
        if base == 0 {
            return (0, 0);
        }
        if !local_active {
            return (base, 0);
        }
        // Keep a tiny control-plane floor (16 KiB/s) so when host/relay local
        // game traffic nears uplink capacity, bulk relay can throttle down near
        // zero instead of holding a rigid 25% minimum reservation.
        let control_floor = (16 * 1024).min(base);
        if local_rate_bps > 0 {
            let utilization_pct = (local_rate_bps.saturating_mul(100)) / base.max(1);
            let local_penalty = if utilization_pct >= 85 {
                180
            } else if utilization_pct >= 60 {
                80
            } else {
                0
            };
            let headroom = base.saturating_sub(local_rate_bps);
            (headroom.max(control_floor), local_penalty)
        } else {
            ((base * 3 / 4).max(control_floor), 0)
        }
    }

    fn effective_rate_bps(&self, local_active: bool, local_rate_bps: u64) -> u64 {
        let (target, _) = self.target_effective_rate_bps(local_active, local_rate_bps);
        target
    }

    fn update_dynamic_rate(&mut self, local_active: bool, local_rate_bps: u64) -> u64 {
        let (target, local_penalty) = self.target_effective_rate_bps(local_active, local_rate_bps);
        self.last_local_saturation_penalty_ms = local_penalty;
        let target_f = target as f64;
        if target_f <= self.smoothed_effective_rate_bps || self.smoothed_effective_rate_bps <= 0.0 {
            // Fast reaction when local game traffic spikes (immediate protection).
            self.smoothed_effective_rate_bps = target_f;
        } else {
            // Smooth ramp-up when local traffic subsides to prevent oscillation.
            self.smoothed_effective_rate_bps =
                self.smoothed_effective_rate_bps * 0.75 + target_f * 0.25;
            if (target_f - self.smoothed_effective_rate_bps).abs() < 4096.0 {
                self.smoothed_effective_rate_bps = target_f;
            }
        }
        self.smoothed_effective_rate_bps.round() as u64
    }

    fn refill(&mut self, now: Instant, effective_rate: u64) {
        if effective_rate == 0 {
            self.last_refill = now;
            return;
        }
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        let burst = (effective_rate / 2).clamp(32 * 1024, 2 * 1024 * 1024) as f64;
        self.tokens = (self.tokens + elapsed * effective_rate as f64).min(burst);
    }

    fn check_pps_budget(&mut self, now: Instant) -> bool {
        if self.config.max_pps == 0 {
            return true;
        }
        if now.duration_since(self.pps_window_start) >= Duration::from_secs(1) {
            self.pps_window_start = now;
            self.pps_count = 0;
        }
        if self.pps_count >= self.config.max_pps {
            return false;
        }
        self.pps_count += 1;
        true
    }

    fn purge_expired(&mut self, now: Instant) -> u64 {
        let max_wait = self.config.max_queue_wait;
        let mut removed = 0u64;
        let mut empty_flows = Vec::new();
        for (key, flow) in self.flows.iter_mut() {
            while let Some(front) = flow.packets.front() {
                if now.duration_since(front.enqueued_at) > max_wait {
                    let pkt = flow.packets.pop_front().unwrap();
                    flow.bytes = flow.bytes.saturating_sub(pkt.len);
                    self.total_bytes = self.total_bytes.saturating_sub(pkt.len);
                    self.total_packets = self.total_packets.saturating_sub(1);
                    self.expired_drops += 1;
                    self.recent_dropped += 1;
                    removed += 1;
                } else {
                    break;
                }
            }
            if flow.packets.is_empty() {
                empty_flows.push(*key);
            }
        }
        for key in empty_flows {
            self.flows.remove(&key);
        }
        if removed > 0 {
            self.active_ring.retain(|k| self.flows.contains_key(k));
        }
        removed
    }

    fn clear_queues(&mut self) {
        self.flows.clear();
        self.flows.shrink_to_fit();
        self.active_ring.clear();
        self.active_ring.shrink_to_fit();
        self.total_packets = 0;
        self.total_bytes = 0;
        self.congestion_level = 0;
        self.load_penalty_ms = 0;
        self.recent_submitted = 0;
        self.recent_dropped = 0;
    }

    fn update_congestion(&mut self, now: Instant) -> u32 {
        let queue_ratio = if self.config.max_queue_packets > 0 {
            (self.total_packets * 100) / self.config.max_queue_packets
        } else {
            0
        };
        let byte_ratio = if self.config.max_queue_bytes > 0 {
            (self.total_bytes * 100) / self.config.max_queue_bytes
        } else {
            0
        };
        let fill_pct = queue_ratio.max(byte_ratio);

        let drop_pct = if self.recent_submitted >= 16 {
            (self.recent_dropped * 100) / self.recent_submitted
        } else {
            0
        };
        if now.duration_since(self.recent_window_start) >= Duration::from_secs(2) {
            self.recent_window_start = now;
            self.recent_submitted = 0;
            self.recent_dropped = 0;
        }

        let (level, queue_penalty) = if fill_pct >= 80 || drop_pct >= 20 {
            (2, 160)
        } else if fill_pct >= 40 || drop_pct >= 5 {
            (1, 50)
        } else {
            (0, 0)
        };
        let penalty = queue_penalty.max(self.last_local_saturation_penalty_ms);
        let eff_level = if self.last_local_saturation_penalty_ms >= 180 {
            level.max(2)
        } else if self.last_local_saturation_penalty_ms >= 80 {
            level.max(1)
        } else {
            level
        };
        self.congestion_level = eff_level;
        self.load_penalty_ms = penalty;
        penalty
    }
}

pub struct RelayScheduler {
    room_name: String,
    my_peer_id: PeerId,
    authorized: AtomicBool,
    auth_epoch: AtomicU64,
    // Lock-free tracking of the relay player's own game traffic.
    last_local_activity_ms: AtomicU64,
    local_window_start_ms: AtomicU64,
    local_window_bytes: AtomicU64,
    local_rate_bps: AtomicU64,
    last_load_penalty_ms: AtomicU32,

    state: Mutex<SchedulerState>,
    notify: Notify,
}

impl RelayScheduler {
    pub fn from_env(my_peer_id: PeerId, room_name: String) -> Self {
        let initial_authorized = Self::initial_auth_from_env(&room_name);
        Self::new(my_peer_id, room_name, initial_authorized, RelayConfig::from_env())
    }

    fn initial_auth_from_env(room_name: &str) -> bool {
        match std::env::var("ET_TERRACOTTA_RELAY_AUTH").as_deref() {
            Ok("1") => {
                if let Ok(bound_room) = std::env::var("ET_TERRACOTTA_RELAY_ROOM") {
                    !bound_room.is_empty() && bound_room == room_name
                } else {
                    true
                }
            }
            Ok("0") => false,
            _ => {
                // In TerraLink mode, player mutual-aid relay is strictly opt-in
                // (default deny). Legacy/upstream unit tests without adaptive
                // paths keep their upstream behavior.
                !adaptive_paths::enabled()
            }
        }
    }

    pub fn new(
        my_peer_id: PeerId,
        room_name: String,
        authorized: bool,
        config: RelayConfig,
    ) -> Self {
        let initial_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1)
            .max(1);
        Self {
            room_name,
            my_peer_id,
            authorized: AtomicBool::new(authorized),
            auth_epoch: AtomicU64::new(initial_epoch),
            last_local_activity_ms: AtomicU64::new(0),
            local_window_start_ms: AtomicU64::new(monotonic_ms()),
            local_window_bytes: AtomicU64::new(0),
            local_rate_bps: AtomicU64::new(0),
            last_load_penalty_ms: AtomicU32::new(0),
            state: Mutex::new(SchedulerState::new(config)),
            notify: Notify::new(),
        }
    }

    pub fn room_name(&self) -> &str {
        &self.room_name
    }

    pub fn is_authorized(&self) -> bool {
        self.authorized.load(Ordering::Acquire)
    }

    pub fn auth_epoch(&self) -> u64 {
        self.auth_epoch.load(Ordering::Acquire)
    }

    pub fn set_policy(
        &self,
        authorized: Option<bool>,
        room_name: Option<&str>,
        rate_limit_bps: Option<u64>,
    ) -> Result<(bool, u64), &'static str> {
        if let Some(target_room) = room_name.filter(|s| !s.is_empty()) {
            if target_room != self.room_name {
                return Err("relay policy room does not match current room");
            }
        }
        let mut st = self.state.lock().unwrap();
        if let Some(rate) = rate_limit_bps {
            st.config.rate_limit_bps = rate;
            st.smoothed_effective_rate_bps = rate as f64;
            let burst = st.config.burst_bytes() as f64;
            st.tokens = st.tokens.min(burst);
        }
        let current_auth = if let Some(auth) = authorized {
            let prev = self.authorized.swap(auth, Ordering::AcqRel);
            if prev != auth {
                self.auth_epoch.fetch_add(1, Ordering::AcqRel);
            }
            if !auth {
                st.clear_queues();
                self.last_load_penalty_ms.store(0, Ordering::Relaxed);
            }
            auth
        } else {
            self.authorized.load(Ordering::Acquire)
        };
        let epoch = self.auth_epoch.load(Ordering::Acquire);
        drop(st);
        self.notify.notify_one();
        Ok((current_auth, epoch))
    }

    pub fn record_local_traffic(&self, bytes: u64) {
        let now_ms = monotonic_ms();
        self.last_local_activity_ms.store(now_ms, Ordering::Relaxed);
        let prev_start = self.local_window_start_ms.load(Ordering::Relaxed);
        let elapsed = now_ms.saturating_sub(prev_start);
        if elapsed >= 500 {
            if self
                .local_window_start_ms
                .compare_exchange(prev_start, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                let accumulated = self.local_window_bytes.swap(bytes, Ordering::Relaxed);
                let bps = accumulated.saturating_mul(1000) / elapsed.max(1);
                self.local_rate_bps.store(bps, Ordering::Relaxed);
                return;
            }
        }
        self.local_window_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    fn local_traffic_snapshot(&self) -> (bool, u64) {
        let now_ms = monotonic_ms();
        let last_ms = self.last_local_activity_ms.load(Ordering::Relaxed);
        let active = last_ms > 0 && now_ms.saturating_sub(last_ms) <= 250;
        let rate = if active {
            self.local_rate_bps.load(Ordering::Relaxed)
        } else {
            0
        };
        (active, rate)
    }

    pub fn load_penalty_ms(&self) -> u32 {
        self.last_load_penalty_ms.load(Ordering::Relaxed)
    }

    pub fn submit(
        &self,
        packet: ZCPacket,
        from_peer_id: PeerId,
        to_peer_id: PeerId,
        next_hop_congested: bool,
    ) -> SubmitResult {
        if !self.is_authorized() {
            let mut st = self.state.lock().unwrap();
            st.unauthorized_drops += 1;
            return SubmitResult::Dropped(DropReason::Unauthorized);
        }

        let len = packet.buf_len();
        let now = Instant::now();
        let (local_active, local_rate_bps) = self.local_traffic_snapshot();

        let mut st = self.state.lock().unwrap();
        st.recent_submitted += 1;
        let effective_rate = st.update_dynamic_rate(local_active, local_rate_bps);
        st.refill(now, effective_rate);

        // Fast path: empty queue, not locally backed up, within token & PPS budget.
        let can_fast_send = st.total_packets == 0
            && !next_hop_congested
            && (effective_rate == 0 || st.tokens >= len as f64);

        if can_fast_send && st.check_pps_budget(now) {
            if effective_rate > 0 {
                st.tokens -= len as f64;
            }
            st.fast_path_packets += 1;
            st.admitted_packets += 1;
            let penalty = st.update_congestion(now);
            self.last_load_penalty_ms.store(penalty, Ordering::Relaxed);
            return SubmitResult::SendNow(packet);
        }

        // Entering the bounded fair pacing queue.
        st.rate_limited_events += 1;
        if next_hop_congested || local_active {
            st.local_priority_yields += 1;
        }
        st.purge_expired(now);

        let key: FlowKey = (from_peer_id, to_peer_id);
        let is_new_flow = !st.flows.contains_key(&key);
        if is_new_flow {
            // Decline admitting additional flows only when the scheduler is
            // genuinely saturated by multiple active queued flows, never when
            // the queue is nearly empty (so an existing flow that just drained
            // cannot be blackholed by a trailing drop-ratio window).
            let saturated_overload = st.congestion_level >= 2
                && st.flows.len() >= 4
                && st.total_packets >= st.config.max_queue_packets / 2;
            if st.flows.len() >= st.config.max_active_flows || saturated_overload {
                st.flow_limit_drops += 1;
                st.recent_dropped += 1;
                let penalty = st.update_congestion(now);
                self.last_load_penalty_ms.store(penalty, Ordering::Relaxed);
                return SubmitResult::Dropped(DropReason::FlowLimit);
            }
        }

        if let Some(flow) = st.flows.get(&key) {
            if flow.packets.len() >= st.config.max_packets_per_flow {
                st.queue_overflow_drops += 1;
                st.recent_dropped += 1;
                let penalty = st.update_congestion(now);
                self.last_load_penalty_ms.store(penalty, Ordering::Relaxed);
                return SubmitResult::Dropped(DropReason::QueueOverflow);
            }
        }

        // Enforce global packet and memory limits fairly: if full, evict a tail
        // packet from the heaviest flow only when the incoming flow is lighter;
        // otherwise drop this packet.
        while st.total_packets >= st.config.max_queue_packets
            || st.total_bytes.saturating_add(len) > st.config.max_queue_bytes
        {
            let incoming_bytes = st.flows.get(&key).map(|f| f.bytes).unwrap_or(0);
            let heaviest = st
                .flows
                .iter()
                .max_by_key(|(_, f)| f.bytes)
                .map(|(k, f)| (*k, f.bytes));
            match heaviest {
                Some((heavy_key, heavy_bytes))
                    if heavy_key != key && heavy_bytes > incoming_bytes + len =>
                {
                    let evicted_info = st.flows.get_mut(&heavy_key).and_then(|heavy_flow| {
                        heavy_flow.packets.pop_back().map(|evicted| {
                            heavy_flow.bytes = heavy_flow.bytes.saturating_sub(evicted.len);
                            (evicted.len, heavy_flow.packets.is_empty())
                        })
                    });
                    if let Some((evicted_len, empty)) = evicted_info {
                        st.total_bytes = st.total_bytes.saturating_sub(evicted_len);
                        st.total_packets = st.total_packets.saturating_sub(1);
                        st.queue_overflow_drops += 1;
                        st.recent_dropped += 1;
                        if empty {
                            st.flows.remove(&heavy_key);
                            st.active_ring.retain(|k| k != &heavy_key);
                        }
                        continue;
                    }
                    break;
                }
                _ => {
                    st.queue_overflow_drops += 1;
                    st.recent_dropped += 1;
                    let penalty = st.update_congestion(now);
                    self.last_load_penalty_ms.store(penalty, Ordering::Relaxed);
                    return SubmitResult::Dropped(DropReason::QueueOverflow);
                }
            }
        }

        if is_new_flow {
            st.flows.insert(key, FlowQueue::new());
            st.active_ring.push_back(key);
        }
        let flow = st.flows.get_mut(&key).unwrap();
        flow.packets.push_back(QueuedRelayPacket {
            packet,
            from_peer_id,
            to_peer_id,
            len,
            enqueued_at: now,
        });
        flow.bytes += len;
        st.total_packets += 1;
        st.total_bytes += len;
        st.enqueued_packets += 1;
        let penalty = st.update_congestion(now);
        self.last_load_penalty_ms.store(penalty, Ordering::Relaxed);
        drop(st);
        self.notify.notify_one();
        SubmitResult::Queued
    }

    // Dequeue up to `max_batch` packets using Deficit Round-Robin once tokens
    // and PPS budget allow. Returns `(ready_packets, next_wakeup_delay)`.
    pub fn poll_ready(
        &self,
        max_batch: usize,
        is_peer_congested: impl Fn(PeerId) -> bool,
    ) -> (Vec<QueuedRelayPacket>, Option<Duration>) {
        if !self.is_authorized() {
            let mut st = self.state.lock().unwrap();
            if st.total_packets > 0 {
                st.clear_queues();
            }
            self.last_load_penalty_ms.store(0, Ordering::Relaxed);
            return (Vec::new(), None);
        }

        const DRR_QUANTUM: usize = 2048;
        let now = Instant::now();
        let (local_active, local_rate_bps) = self.local_traffic_snapshot();

        let mut st = self.state.lock().unwrap();
        let effective_rate = st.update_dynamic_rate(local_active, local_rate_bps);
        st.refill(now, effective_rate);
        st.purge_expired(now);

        if st.total_packets == 0 {
            let penalty = st.update_congestion(now);
            self.last_load_penalty_ms.store(penalty, Ordering::Relaxed);
            return (Vec::new(), None);
        }

        let mut ready = Vec::new();
        let mut wait_needed: Option<Duration> = None;
        let mut spins = 0usize;
        let max_spins = st.active_ring.len().saturating_mul(2).max(1);

        while ready.len() < max_batch && !st.active_ring.is_empty() && spins < max_spins {
            let key = st.active_ring.pop_front().unwrap();
            let Some(mut flow) = st.flows.remove(&key) else {
                continue;
            };
            flow.deficit = flow.deficit.saturating_add(DRR_QUANTUM).min(64 * 1024);

            let mut stalled_on_global_budget = false;
            while ready.len() < max_batch {
                let Some(front) = flow.packets.front() else {
                    break;
                };
                if now.duration_since(front.enqueued_at) > st.config.max_queue_wait {
                    let expired = flow.packets.pop_front().unwrap();
                    flow.bytes = flow.bytes.saturating_sub(expired.len);
                    st.total_bytes = st.total_bytes.saturating_sub(expired.len);
                    st.total_packets = st.total_packets.saturating_sub(1);
                    st.expired_drops += 1;
                    st.recent_dropped += 1;
                    continue;
                }
                if front.len > flow.deficit {
                    break;
                }
                if is_peer_congested(front.to_peer_id) {
                    st.local_priority_yields += 1;
                    wait_needed = Some(wait_needed.map_or(Duration::from_millis(5), |d| d.min(Duration::from_millis(5))));
                    break;
                }
                if effective_rate > 0 && st.tokens < front.len as f64 {
                    let deficit_bytes = (front.len as f64 - st.tokens).max(1.0);
                    let wait_ms = ((deficit_bytes * 1000.0) / effective_rate as f64)
                        .ceil()
                        .clamp(1.0, 25.0) as u64;
                    wait_needed = Some(Duration::from_millis(wait_ms));
                    stalled_on_global_budget = true;
                    break;
                }
                if !st.check_pps_budget(now) {
                    wait_needed = Some(Duration::from_millis(10));
                    stalled_on_global_budget = true;
                    break;
                }

                let pkt = flow.packets.pop_front().unwrap();
                if effective_rate > 0 {
                    st.tokens = (st.tokens - pkt.len as f64).max(0.0);
                }
                flow.bytes = flow.bytes.saturating_sub(pkt.len);
                flow.deficit = flow.deficit.saturating_sub(pkt.len);
                st.total_bytes = st.total_bytes.saturating_sub(pkt.len);
                st.total_packets = st.total_packets.saturating_sub(1);
                st.admitted_packets += 1;
                st.paced_packets += 1;
                let wait_us = now.duration_since(pkt.enqueued_at).as_micros() as u64;
                st.wait_samples += 1;
                st.total_wait_us = st.total_wait_us.saturating_add(wait_us);
                st.max_queue_wait_us = st.max_queue_wait_us.max(wait_us);
                ready.push(pkt);
            }

            if !flow.packets.is_empty() {
                st.flows.insert(key, flow);
                st.active_ring.push_back(key);
            }

            spins += 1;
            if stalled_on_global_budget {
                break;
            }
        }

        let penalty = st.update_congestion(now);
        self.last_load_penalty_ms.store(penalty, Ordering::Relaxed);
        let next_delay = if st.total_packets == 0 {
            None
        } else {
            Some(wait_needed.unwrap_or_else(|| Duration::from_millis(2)))
        };
        (ready, next_delay)
    }

    pub async fn wait_for_work(&self) {
        self.notify.notified().await;
    }

    /// Record the outcome of submitting a relay-forwarded packet to local
    /// transport (`send_msg_internal`). `ok == true` means accepted by local
    /// transport send (not remote peer acknowledgment).
    pub fn record_send_result(&self, ok: bool) {
        let mut st = self.state.lock().unwrap();
        if ok {
            st.sent_packets += 1;
        } else {
            st.send_failed_packets += 1;
        }
    }

    pub fn record_revoked_drops(&self, count: u64) {
        if count == 0 {
            return;
        }
        let mut st = self.state.lock().unwrap();
        st.unauthorized_drops += count;
    }

    pub fn status(&self, identity_fingerprint: String) -> RelayStatusResponse {
        let (local_active, local_rate_bps) = self.local_traffic_snapshot();
        let st = self.state.lock().unwrap();
        let avg_wait = if st.wait_samples > 0 {
            st.total_wait_us / st.wait_samples
        } else {
            0
        };
        RelayStatusResponse {
            authorized: self.is_authorized(),
            room_name: self.room_name.clone(),
            peer_id: self.my_peer_id,
            identity_fingerprint,
            auth_epoch: self.auth_epoch(),
            rate_limit_bps: st.config.rate_limit_bps,
            effective_rate_bps: st.effective_rate_bps(local_active, local_rate_bps),
            active_flows: st.flows.len() as u32,
            queued_packets: st.total_packets as u32,
            queued_bytes: st.total_bytes as u64,
            admitted_packets: st.admitted_packets,
            paced_packets: st.paced_packets,
            rate_limited_events: st.rate_limited_events,
            queue_overflow_drops: st.queue_overflow_drops,
            expired_drops: st.expired_drops,
            unauthorized_drops: st.unauthorized_drops,
            flow_limit_drops: st.flow_limit_drops,
            local_priority_yields: st.local_priority_yields,
            avg_queue_wait_us: avg_wait,
            max_queue_wait_us: st.max_queue_wait_us,
            congestion_level: st.congestion_level,
            load_penalty_ms: st.load_penalty_ms,
            sent_packets: st.sent_packets,
            send_failed_packets: st.send_failed_packets,
            enqueued_packets: st.enqueued_packets,
            fast_path_packets: st.fast_path_packets,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::packet_def::PacketType;

    fn make_pkt(from: PeerId, to: PeerId, size: usize) -> ZCPacket {
        let payload = vec![0xABu8; size];
        let mut p = ZCPacket::new_with_payload(&payload);
        p.fill_peer_manager_hdr(from, to, PacketType::Data as u8);
        p
    }

    fn test_config(rate_bps: u64) -> RelayConfig {
        RelayConfig {
            rate_limit_bps: rate_bps,
            max_queue_packets: 64,
            max_packets_per_flow: 32,
            max_queue_bytes: 64 * 1024,
            max_queue_wait: Duration::from_millis(120),
            max_active_flows: 8,
            max_pps: 8000,
        }
    }

    #[test]
    fn unauthorized_relay_rejects_and_revocation_drains_queues() {
        let sched = RelayScheduler::new(99, "room-a".to_string(), false, test_config(100_000));
        assert!(matches!(
            sched.submit(make_pkt(1, 2, 1000), 1, 2, false),
            SubmitResult::Dropped(DropReason::Unauthorized)
        ));
        assert_eq!(sched.status("fp".into()).unauthorized_drops, 1);

        // Wrong room cannot change policy.
        assert!(sched.set_policy(Some(true), Some("room-b"), None).is_err());
        assert!(!sched.is_authorized());

        // Matching room enables relay and queues when congested.
        let (auth, epoch1) = sched.set_policy(Some(true), Some("room-a"), None).unwrap();
        assert!(auth);
        assert!(matches!(
            sched.submit(make_pkt(1, 2, 1000), 1, 2, true),
            SubmitResult::Queued
        ));
        assert_eq!(sched.status("fp".into()).queued_packets, 1);

        // Revocation advances epoch and immediately releases queued memory.
        let (auth2, epoch2) = sched.set_policy(Some(false), Some("room-a"), None).unwrap();
        assert!(!auth2);
        assert!(epoch2 > epoch1);
        let st = sched.status("fp".into());
        assert_eq!(st.queued_packets, 0);
        assert_eq!(st.queued_bytes, 0);
        assert_eq!(st.active_flows, 0);
    }

    #[test]
    fn drr_fairness_serves_small_flow_alongside_heavy_flow() {
        let mut cfg = test_config(10_000_000);
        cfg.max_queue_packets = 16;
        cfg.max_packets_per_flow = 16;
        let sched = RelayScheduler::new(99, "room-a".to_string(), true, cfg);

        // Enqueue 10 packets on heavy flow (1 -> 2) and 3 on light flow (3 -> 4)
        // while next hop is momentarily backed up so they enter the fair queue.
        for _ in 0..10 {
            assert!(matches!(
                sched.submit(make_pkt(1, 2, 1200), 1, 2, true),
                SubmitResult::Queued
            ));
        }
        for _ in 0..3 {
            assert!(matches!(
                sched.submit(make_pkt(3, 4, 200), 3, 4, true),
                SubmitResult::Queued
            ));
        }

        // First poll of 4 packets must include packets from BOTH flows.
        let (batch, _) = sched.poll_ready(4, |_| false);
        assert_eq!(batch.len(), 4);
        assert!(batch.iter().any(|p| p.from_peer_id == 1));
        assert!(batch.iter().any(|p| p.from_peer_id == 3));
    }

    #[test]
    fn expired_packets_are_dropped_instead_of_adding_stale_latency() {
        let mut cfg = test_config(10_000_000);
        cfg.max_queue_wait = Duration::from_millis(25);
        let sched = RelayScheduler::new(99, "room-a".to_string(), true, cfg);
        assert!(matches!(
            sched.submit(make_pkt(1, 2, 500), 1, 2, true),
            SubmitResult::Queued
        ));
        std::thread::sleep(Duration::from_millis(40));
        let (batch, next) = sched.poll_ready(8, |_| false);
        assert!(batch.is_empty());
        assert!(next.is_none());
        assert_eq!(sched.status("fp".into()).expired_drops, 1);
    }

    #[test]
    fn local_game_traffic_scales_down_effective_relay_rate() {
        let sched = RelayScheduler::new(99, "room-a".to_string(), true, test_config(4 * 1024 * 1024));
        let idle_rate = sched.status("fp".into()).effective_rate_bps;
        assert_eq!(idle_rate, 4 * 1024 * 1024);

        sched.record_local_traffic(256 * 1024);
        let active_rate = sched.status("fp".into()).effective_rate_bps;
        assert!(active_rate < idle_rate);
        assert!(active_rate >= 1024 * 1024);
    }

    #[test]
    fn flow_cap_and_memory_cap_protect_relay_resources() {
        let mut cfg = test_config(10_000_000);
        cfg.max_active_flows = 2;
        cfg.max_queue_bytes = 2500;
        let sched = RelayScheduler::new(99, "room-a".to_string(), true, cfg);
        assert!(matches!(
            sched.submit(make_pkt(1, 2, 900), 1, 2, true),
            SubmitResult::Queued
        ));
        assert!(matches!(
            sched.submit(make_pkt(3, 4, 900), 3, 4, true),
            SubmitResult::Queued
        ));
        // Third distinct flow exceeds max_active_flows.
        assert!(matches!(
            sched.submit(make_pkt(5, 6, 900), 5, 6, true),
            SubmitResult::Dropped(DropReason::FlowLimit)
        ));
        // Additional packet on existing flow exceeds max_queue_bytes (2500).
        assert!(matches!(
            sched.submit(make_pkt(1, 2, 900), 1, 2, true),
            SubmitResult::Dropped(DropReason::QueueOverflow)
        ));
    }

    #[test]
    fn relay_packet_statistics_never_double_count_and_track_send_outcomes() {
        let sched = RelayScheduler::new(99, "room-stats".to_string(), true, test_config(10_000_000));

        // 2 fast-path packets: 1 send succeeds, 1 send fails
        assert!(matches!(
            sched.submit(make_pkt(1, 2, 400), 1, 2, false),
            SubmitResult::SendNow(_)
        ));
        sched.record_send_result(true);
        assert!(matches!(
            sched.submit(make_pkt(1, 2, 400), 1, 2, false),
            SubmitResult::SendNow(_)
        ));
        sched.record_send_result(false);

        // 3 queued/paced packets (next hop congested on submit)
        for _ in 0..3 {
            assert!(matches!(
                sched.submit(make_pkt(1, 2, 400), 1, 2, true),
                SubmitResult::Queued
            ));
        }
        let (batch, _) = sched.poll_ready(16, |_| false);
        assert_eq!(batch.len(), 3);
        // Simulate 2 successful sends and 1 revoked drop before send
        sched.record_send_result(true);
        sched.record_send_result(true);
        sched.record_revoked_drops(1);

        let st = sched.status("fp".into());
        assert_eq!(st.fast_path_packets, 2);
        assert_eq!(st.enqueued_packets, 3);
        assert_eq!(st.paced_packets, 3);
        // admitted_packets is fast_path + paced (2 + 3 = 5), NEVER 2 + 3 + 3 = 8
        assert_eq!(st.admitted_packets, st.fast_path_packets + st.paced_packets);
        assert_eq!(st.admitted_packets, 5);
        assert_eq!(st.sent_packets, 3);
        assert_eq!(st.send_failed_packets, 1);
        assert_eq!(st.unauthorized_drops, 1);
        assert!(st.sent_packets + st.send_failed_packets <= st.admitted_packets);
    }

    #[test]
    fn high_local_game_traffic_throttles_relay_below_quarter_floor_and_raises_penalty() {
        let base = 4 * 1024 * 1024;
        let sched = RelayScheduler::new(99, "room-dyn".to_string(), true, test_config(base));
        // Simulate sustained local game traffic >= 95% of uplink cap (3.9 MiB/s)
        sched.last_local_activity_ms.store(monotonic_ms(), Ordering::Relaxed);
        sched.local_rate_bps.store(base - 32 * 1024, Ordering::Relaxed);

        let _ = sched.submit(make_pkt(1, 2, 1200), 1, 2, false);
        let st = sched.status("fp".into());
        // Must throttle far below the legacy 25% (1 MiB/s) floor to protect host game uplink
        assert!(st.effective_rate_bps <= 64 * 1024);
        assert!(st.effective_rate_bps >= 16 * 1024);
        assert!(st.load_penalty_ms >= 180);

        // Once local traffic stops, smooth ramp-back avoids an abrupt spike
        sched.last_local_activity_ms.store(0, Ordering::Relaxed);
        sched.local_rate_bps.store(0, Ordering::Relaxed);
        let mut st_lock = sched.state.lock().unwrap();
        let step1 = st_lock.update_dynamic_rate(false, 0);
        let step2 = st_lock.update_dynamic_rate(false, 0);
        assert!(step1 < base);
        assert!(step2 > step1);
    }
}
