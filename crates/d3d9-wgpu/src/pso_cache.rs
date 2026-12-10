//! Bounded clock-LRU pipeline cache (`PsoCache`) replacing the hard 4,096-entry flush in
//! `Device::execute_draw`. Hot pipelines survive capacity pressure while cold entries evict
//! incrementally without full-cache rebuild hitches.

use crate::fxhash::Map;
use std::borrow::Borrow;
use std::hash::Hash;

/// Default maximum cached render pipelines before incremental cold eviction begins.
pub(crate) const DEFAULT_CAPACITY: usize = 4096;

/// Fraction of capacity evicted per sweep when full (1/8 = 512 entries at 4096 capacity),
/// amortized across misses instead of wiping all 4,096 active entries at once.
const EVICT_BATCH_DIVISOR: usize = 8;

/// Cache telemetry exposed for diagnostics and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PsoCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub sweeps: u64,
}

struct Entry<K, V> {
    key: K,
    value: V,
    /// Two-bit clock counter (`0..=3`): inserts start at 1, hits saturate at 3, sweeps decrement.
    score: u8,
}

const MAX_SCORE: u8 = 3;

/// Bounded hash-indexed clock-LRU map with O(1) hits and incremental cold eviction.
pub(crate) struct PsoCache<K, V> {
    capacity: usize,
    index: Map<K, usize>,
    entries: Vec<Option<Entry<K, V>>>,
    free: Vec<usize>,
    hand: usize,
    stats: PsoCacheStats,
}

impl<K: Eq + Hash + Clone, V> PsoCache<K, V> {
    pub(crate) fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            index: Map::default(),
            entries: Vec::new(),
            free: Vec::new(),
            hand: 0,
            stats: PsoCacheStats::default(),
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.index.len()
    }

    #[inline]
    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.index.contains_key(key)
    }

    #[inline]
    pub(crate) fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let &slot = self.index.get(key)?;
        self.stats.hits += 1;
        let entry = self.entries[slot].as_mut()?;
        entry.score = entry.score.saturating_add(1).min(MAX_SCORE);
        Some(&mut entry.value)
    }

    pub(crate) fn retain<F>(&mut self, mut keep: F)
    where
        F: FnMut(&K, &V) -> bool,
    {
        for (slot, cell) in self.entries.iter_mut().enumerate() {
            let drop_it = match cell.as_ref() {
                Some(entry) => !keep(&entry.key, &entry.value),
                None => false,
            };
            if drop_it {
                if let Some(removed) = cell.take() {
                    self.index.remove(&removed.key);
                    self.free.push(slot);
                }
            }
        }
    }

    /// Inserts or replaces `key`. When at capacity, evicts cold entries via a clock sweep
    /// instead of clearing the whole cache.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        if let Some(&slot) = self.index.get(&key) {
            if let Some(entry) = self.entries[slot].as_mut() {
                entry.value = value;
                entry.score = entry.score.saturating_add(1).min(MAX_SCORE);
                return;
            }
        }
        self.stats.misses += 1;
        if self.index.len() >= self.capacity {
            self.evict_cold();
        }
        let slot = if let Some(slot) = self.free.pop() {
            self.entries[slot] = Some(Entry {
                key: key.clone(),
                value,
                score: 1,
            });
            slot
        } else {
            let slot = self.entries.len();
            self.entries.push(Some(Entry {
                key: key.clone(),
                value,
                score: 1,
            }));
            slot
        };
        self.index.insert(key, slot);
    }

    pub(crate) fn clear(&mut self) {
        self.index.clear();
        self.entries.clear();
        self.free.clear();
        self.hand = 0;
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> PsoCacheStats {
        self.stats
    }

    /// Clock-evicts up to `max(1, capacity / EVICT_BATCH_DIVISOR)` unreferenced entries.
    fn evict_cold(&mut self) {
        let target = (self.capacity / EVICT_BATCH_DIVISOR).max(1);
        let n = self.entries.len();
        if n == 0 {
            return;
        }
        self.stats.sweeps += 1;
        let mut evicted = 0usize;
        // At most MAX_SCORE + 1 revolutions: scores decrement by 1 per pass until 0.
        let max_steps = n.saturating_mul(usize::from(MAX_SCORE) + 1);
        for _ in 0..max_steps {
            if evicted >= target || self.index.is_empty() {
                break;
            }
            if self.hand >= n {
                self.hand = 0;
            }
            let slot = self.hand;
            self.hand += 1;
            let evict_now = match self.entries[slot].as_mut() {
                Some(e) if e.score > 0 => {
                    e.score -= 1;
                    false
                }
                Some(_) => true,
                None => false,
            };
            if evict_now {
                if let Some(removed) = self.entries[slot].take() {
                    self.index.remove(&removed.key);
                    self.free.push(slot);
                    evicted += 1;
                    self.stats.evictions += 1;
                }
            }
        }
    }
}

impl<K: Eq + Hash + Clone, V> Default for PsoCache<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_entries_survive_bounded_eviction() {
        let mut cache = PsoCache::with_capacity(16);
        for i in 0..16u32 {
            cache.insert(i, i * 10);
        }
        // Touch keys 0..4 so they carry a higher clock score than one-shot entries.
        for i in 0..4u32 {
            assert_eq!(cache.get_mut(&i).copied(), Some(i * 10));
        }
        cache.insert(100, 1000);
        // Insert a wave of cold keys; hot keys 0..4 (and newly touched keys) remain cached,
        // and the cache never drops to empty like the old 4096 clear().
        for i in 101..120u32 {
            for hot in 0..4u32 {
                let _ = cache.get_mut(&hot);
            }
            cache.insert(i, i * 10);
            assert!(cache.len() <= 16);
            assert!(
                cache.len() >= 12,
                "eviction must be incremental, len={}",
                cache.len()
            );
        }
        for hot in 0..4u32 {
            assert!(cache.contains_key(&hot), "hot key {hot} was evicted");
        }
        let s = cache.stats();
        assert!(s.evictions > 0);
        assert!(s.hits > 0);
        assert!(s.sweeps > 0);
    }

    #[test]
    fn replace_existing_key_does_not_grow_len() {
        let mut cache = PsoCache::with_capacity(4);
        cache.insert(1u32, "a");
        cache.insert(1u32, "b");
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get_mut(&1u32).copied(), Some("b"));
    }

    #[test]
    fn clear_resets_cache_cleanly() {
        let mut cache = PsoCache::with_capacity(8);
        for i in 0..8u32 {
            cache.insert(i, i);
        }
        cache.clear();
        assert_eq!(cache.len(), 0);
        cache.insert(99, 99);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get_mut(&99).copied(), Some(99));
    }
}
