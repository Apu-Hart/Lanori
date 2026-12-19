use std::{
    cell::UnsafeCell,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
        LazyLock,
    },
    time::Instant,
};

static MONO_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn mono_now_ms() -> u64 {
    MONO_EPOCH.elapsed().as_millis() as u64
}

pub struct WindowLatency {
    latency_us_window: Vec<AtomicU32>,
    latency_us_window_index: AtomicU32,
    latency_us_window_size: u32,

    sum: AtomicU32,
    count: AtomicU32,
    consecutive_timeouts: AtomicU32,
    last_sample_ms: AtomicU64,
}

impl std::fmt::Debug for WindowLatency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WindowLatency")
            .field("count", &self.count)
            .field("window_size", &self.latency_us_window_size)
            .field("window_latency", &self.get_latency_us::<u32>())
            .finish()
    }
}

impl WindowLatency {
    pub fn new(window_size: u32) -> Self {
        Self {
            latency_us_window: (0..window_size).map(|_| AtomicU32::new(0)).collect(),
            latency_us_window_index: AtomicU32::new(0),
            latency_us_window_size: window_size,

            sum: AtomicU32::new(0),
            count: AtomicU32::new(0),
            consecutive_timeouts: AtomicU32::new(0),
            last_sample_ms: AtomicU64::new(0),
        }
    }

    pub fn record_latency(&self, latency_us: u32) {
        self.consecutive_timeouts.store(0, Relaxed);
        self.last_sample_ms.store(mono_now_ms().max(1), Relaxed);
        let index = self.latency_us_window_index.fetch_add(1, Relaxed);
        if self.count.load(Relaxed) < self.latency_us_window_size {
            self.count.fetch_add(1, Relaxed);
        }

        let index = index % self.latency_us_window_size;
        let old_lat = self.latency_us_window[index as usize].swap(latency_us, Relaxed);

        if old_lat < latency_us {
            self.sum.fetch_add(latency_us - old_lat, Relaxed);
        } else {
            self.sum.fetch_sub(old_lat - latency_us, Relaxed);
        }
    }

    pub fn record_timeout(&self) {
        self.consecutive_timeouts.fetch_add(1, Relaxed);
    }

    pub fn sample_age_ms(&self) -> u64 {
        let last = self.last_sample_ms.load(Relaxed);
        if last == 0 {
            u64::MAX
        } else {
            mono_now_ms().saturating_sub(last)
        }
    }

    pub fn probe_stats(&self) -> (u32, u64, u32) {
        let sequence = self.latency_us_window_index.load(Relaxed);
        let count = self.count.load(Relaxed).min(self.latency_us_window_size);
        let mut jitter = 0;
        for index in 1..count {
            let right = sequence.wrapping_sub(index) % self.latency_us_window_size;
            let left = sequence.wrapping_sub(index + 1) % self.latency_us_window_size;
            let right = self.latency_us_window[right as usize].load(Relaxed);
            let left = self.latency_us_window[left as usize].load(Relaxed);
            jitter += u64::from(right.abs_diff(left));
        }
        (sequence, jitter / u64::from(count.saturating_sub(1).max(1)), self.consecutive_timeouts.load(Relaxed))
    }

    pub fn get_latency_us<T: From<u32> + std::ops::Div<Output = T>>(&self) -> T {
        let count = self.count.load(Relaxed);
        let sum = self.sum.load(Relaxed);
        if count == 0 {
            0.into()
        } else {
            (T::from(sum)) / T::from(count)
        }
    }
}

#[derive(Debug)]
pub struct Throughput {
    tx_bytes: UnsafeCell<u64>,
    rx_bytes: UnsafeCell<u64>,
    tx_packets: UnsafeCell<u64>,
    rx_packets: UnsafeCell<u64>,
}

impl Clone for Throughput {
    fn clone(&self) -> Self {
        Self {
            tx_bytes: UnsafeCell::new(unsafe { *self.tx_bytes.get() }),
            rx_bytes: UnsafeCell::new(unsafe { *self.rx_bytes.get() }),
            tx_packets: UnsafeCell::new(unsafe { *self.tx_packets.get() }),
            rx_packets: UnsafeCell::new(unsafe { *self.rx_packets.get() }),
        }
    }
}

// add sync::Send and sync::Sync traits to Throughput
unsafe impl Send for Throughput {}
unsafe impl Sync for Throughput {}

impl Default for Throughput {
    fn default() -> Self {
        Self {
            tx_bytes: UnsafeCell::new(0),
            rx_bytes: UnsafeCell::new(0),
            tx_packets: UnsafeCell::new(0),
            rx_packets: UnsafeCell::new(0),
        }
    }
}

impl Throughput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tx_bytes(&self) -> u64 {
        unsafe { *self.tx_bytes.get() }
    }

    pub fn rx_bytes(&self) -> u64 {
        unsafe { *self.rx_bytes.get() }
    }

    pub fn tx_packets(&self) -> u64 {
        unsafe { *self.tx_packets.get() }
    }

    pub fn rx_packets(&self) -> u64 {
        unsafe { *self.rx_packets.get() }
    }

    pub fn record_tx_bytes(&self, bytes: u64) {
        unsafe {
            *self.tx_bytes.get() += bytes;
            *self.tx_packets.get() += 1;
        }
    }

    pub fn record_rx_bytes(&self, bytes: u64) {
        unsafe {
            *self.rx_bytes.get() += bytes;
            *self.rx_packets.get() += 1;
        }
    }
}
