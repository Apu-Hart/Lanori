//! Network-epoch-aware failure cache for direct connection and hole-punching paths.
//!
//! Replaces static 300s / 3600s peer/URL blacklists that lingered across Wi-Fi /
//! cellular / DHCP switches. Entries caused by transient reachability failures are
//! scoped to the `network_epoch` in which they occurred and invalidate immediately
//! when the OS network monitor bumps the epoch. Permanent protocol incompatibility
//! (e.g. `InvalidServiceKey`) survives network switches until normal TTL expiry.

use std::hash::Hash;
use std::time::{Duration, Instant};

use dashmap::DashMap;

#[derive(Clone, Debug)]
struct FailureEntry {
    epoch: u64,
    expires_at: Instant,
    protocol_unsupported: bool,
}

pub struct NetworkAwareBlacklist<K: Eq + Hash> {
    entries: DashMap<K, FailureEntry>,
}

impl<K: Eq + Hash> Default for NetworkAwareBlacklist<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + Hash> NetworkAwareBlacklist<K> {
    pub fn new() -> Self {
        Self {
            entries: DashMap::new(),
        }
    }

    pub fn insert_transient(&self, key: K, epoch: u64, ttl: Duration) {
        use dashmap::mapref::entry::Entry;
        let incoming = FailureEntry {
            epoch, expires_at: Instant::now() + ttl, protocol_unsupported: false,
        };
        match self.entries.entry(key) {
            Entry::Vacant(entry) => { entry.insert(incoming); }
            Entry::Occupied(mut entry) => {
                let current = entry.get();
                if current.expires_at <= Instant::now()
                    || (!current.protocol_unsupported && current.epoch <= epoch)
                {
                    entry.insert(incoming);
                }
            }
        }
    }

    pub fn insert_protocol_unsupported(&self, key: K, epoch: u64, ttl: Duration) {
        self.entries.insert(
            key,
            FailureEntry {
                epoch,
                expires_at: Instant::now() + ttl,
                protocol_unsupported: true,
            },
        );
    }

    pub fn contains(&self, key: &K, current_epoch: u64) -> bool {
        let now = Instant::now();
        let stale = |entry: &FailureEntry| {
            entry.expires_at <= now || (!entry.protocol_unsupported && entry.epoch < current_epoch)
        };
        self.entries.remove_if(key, |_, entry| stale(entry));
        self.entries.get(key).is_some_and(|entry|
            !stale(&entry) && (entry.protocol_unsupported || entry.epoch == current_epoch))

    }

    pub fn cleanup(&self, current_epoch: u64) {
        let now = Instant::now();
        self.entries.retain(|_, v| {
            v.expires_at > now && (v.protocol_unsupported || v.epoch >= current_epoch)
        });
    }

    pub fn invalidate_transient_for_new_epoch(&self, new_epoch: u64) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, v| v.protocol_unsupported || v.epoch >= new_epoch);
        before.saturating_sub(self.entries.len())
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_entries_invalidate_on_epoch_change_while_protocol_errors_persist() {
        let cache = NetworkAwareBlacklist::new();
        cache.insert_transient(("peer-1", "udp://1.2.3.4:11010"), 1, Duration::from_secs(300));
        cache.insert_protocol_unsupported(
            ("peer-2", "udp://5.6.7.8:11010"),
            1,
            Duration::from_secs(3600),
        );

        assert!(cache.contains(&("peer-1", "udp://1.2.3.4:11010"), 1));
        assert!(cache.contains(&("peer-2", "udp://5.6.7.8:11010"), 1));

        // Network switch bumps epoch to 2: transient failure invalidates immediately.
        assert!(!cache.contains(&("peer-1", "udp://1.2.3.4:11010"), 2));
        // Protocol incompatibility survives until its own TTL.
        assert!(cache.contains(&("peer-2", "udp://5.6.7.8:11010"), 2));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn stale_probes_cannot_overwrite_new_epoch_or_protocol_failures() {
        let cache = NetworkAwareBlacklist::new();
        let ttl = Duration::from_secs(30);
        cache.insert_transient("listener", 3, ttl);
        cache.insert_transient("listener", 2, ttl);
        assert!(!cache.contains(&"listener", 2));
        assert!(cache.contains(&"listener", 3));
        cache.insert_protocol_unsupported("listener", 3, ttl);
        cache.insert_transient("listener", 4, ttl);
        assert!(cache.contains(&"listener", 5));
    }

    #[test]
    fn expired_entries_are_purged_even_within_same_epoch() {
        let cache = NetworkAwareBlacklist::new();
        cache.insert_transient("k1", 3, Duration::from_millis(20));
        assert!(cache.contains(&"k1", 3));
        std::thread::sleep(Duration::from_millis(35));
        assert!(!cache.contains(&"k1", 3));
        assert_eq!(cache.len(), 0);
    }
}
