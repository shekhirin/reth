//! Two-way storage cache shared by prewarming and block execution.
//!
//! A hit must not transfer exclusive ownership of a cache line from one reader to another.
//! Each set therefore has an optimistic read path: read a published version, copy the slot,
//! and reject the copy if a writer intervened. A race costs a miss, never a wait or a retry.

use super::{CacheStatsHandler, CachedStatus};
use alloy_primitives::{map::DefaultHashBuilder, Address, StorageKey, StorageValue};
use reth_concurrency::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::{fmt, hash::BuildHasher};

pub(super) struct StorageCache {
    sets: Box<[Set]>,
    hasher: DefaultHashBuilder,
    epoch: AtomicU64,
    /// Keep contended fill counters away from the epoch and hash state read on every hit.
    pub(super) stats: Box<CacheStatsHandler>,
}

impl fmt::Debug for StorageCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageCache").field("stats", &self.stats).finish_non_exhaustive()
    }
}

impl StorageCache {
    pub(super) fn new(bytes: usize) -> Self {
        let count = bytes / size_of::<Set>();
        let sets = if reth_concurrency::sync::IS_SIMULATED {
            // Shuttle atomics must be constructed inside the simulation.
            std::iter::repeat_with(Set::default).take(count).collect()
        } else {
            // SAFETY: The native set contains only zero-valid atomic integers. Use a zeroed
            // allocation so untouched pages of the multi-GiB cache need not be faulted in.
            unsafe { Box::<[Set]>::new_zeroed_slice(count).assume_init() }
        };
        Self {
            sets,
            hasher: DefaultHashBuilder::default(),
            epoch: AtomicU64::new(0),
            stats: Box::new(CacheStatsHandler::new(count * 2)),
        }
    }

    #[inline]
    fn locate(&self, key: &(Address, StorageKey)) -> (&Set, u32) {
        let hash = self.hasher.hash_one(key);
        // Multiply-high maps the hash to a non-power-of-two set count. Zero denotes an
        // empty way; tags only reject misses, and never substitute for comparing the key.
        let index = ((u128::from(hash) * self.sets.len() as u128) >> 64) as usize;
        (&self.sets[index], ((hash & u64::from(u32::MAX)) as u32).max(1))
    }

    #[inline]
    pub(super) fn get(&self, key: &(Address, StorageKey)) -> Option<StorageValue> {
        let (set, tag) = self.locate(key);
        set.get(self.epoch.load(Ordering::Relaxed), tag, key)
    }

    #[inline]
    pub(super) fn get_or_try_insert_with<E>(
        &self,
        key: (Address, StorageKey),
        load: impl FnOnce() -> Result<StorageValue, E>,
    ) -> Result<CachedStatus<StorageValue>, E> {
        let (set, tag) = self.locate(&key);
        let epoch = self.epoch.load(Ordering::Relaxed);
        if let Some(value) = set.get(epoch, tag, &key) {
            return Ok(CachedStatus::Cached(value))
        }
        // Never hold the writer lock across a database read or seed a newer parent with it.
        let value = load()?;
        if self.epoch.load(Ordering::Relaxed) == epoch {
            set.insert(epoch, tag, &key, value, &self.stats);
        }
        Ok(CachedStatus::NotCached(value))
    }

    #[inline]
    pub(super) fn insert(&self, key: (Address, StorageKey), value: StorageValue) {
        let (set, tag) = self.locate(&key);
        set.insert(self.epoch.load(Ordering::Relaxed), tag, &key, value, &self.stats);
    }

    pub(super) fn clear(&self) {
        // Checkout and post-state updates exclude readers and writers. Never recycle an
        // epoch: if the counter is exhausted the cache stays disabled.
        self.epoch.update(Ordering::Release, Ordering::Relaxed, |epoch| epoch.saturating_add(1));
        self.stats.reset_size();
    }
}

/// One line of metadata and addresses, then one line per slot and value. Two entries
/// occupy three 64-byte lines rather than four, and a tag miss touches only the first.
#[derive(Default)]
#[repr(C, align(64))]
struct Set {
    version: AtomicU64,
    epoch: AtomicU64,
    tags: [AtomicU32; 2],
    addresses: [[AtomicU32; 5]; 2],
    slots: [Slot; 2],
}

impl Set {
    #[inline]
    fn matches(&self, way: usize, (address, slot): &(Address, StorageKey)) -> bool {
        // A matching tag almost always identifies a hit. Compare the entire key without
        // short-circuiting on each word.
        let address_diff = self.addresses[way]
            .iter()
            .zip(address.as_slice().as_chunks::<4>().0)
            .fold(0, |diff, (word, bytes)| {
                diff | (word.load(Ordering::Relaxed) ^ u32::from_ne_bytes(*bytes))
            });
        let slot_diff = self.slots[way].key.iter().zip(slot.as_slice().as_chunks::<8>().0).fold(
            0,
            |diff, (word, bytes)| {
                diff | (word.load(Ordering::Relaxed) ^ u64::from_ne_bytes(*bytes))
            },
        );
        u64::from(address_diff) | slot_diff == 0
    }

    #[inline]
    fn get(&self, epoch: u64, tag: u32, key: &(Address, StorageKey)) -> Option<StorageValue> {
        let before = self.version.load(Ordering::Acquire);
        if before & 1 != 0 || epoch == u64::MAX || self.epoch.load(Ordering::Relaxed) != epoch {
            return None
        }
        let way = self.tags.iter().position(|t| t.load(Ordering::Relaxed) == tag)?;
        if !self.matches(way, key) {
            return None
        }
        let value = StorageValue::from_limbs(
            self.slots[way].value.each_ref().map(|word| word.load(Ordering::Relaxed)),
        );
        // If any field was read from a newer writer, this fence synchronizes with that
        // writer's release fence. The final load must then observe at least its odd version.
        fence(Ordering::Acquire);
        (before == self.version.load(Ordering::Relaxed)).then_some(value)
    }

    fn insert(
        &self,
        epoch: u64,
        tag: u32,
        key: &(Address, StorageKey),
        value: StorageValue,
        stats: &CacheStatsHandler,
    ) {
        let version = self.version.load(Ordering::Relaxed);
        // Concurrent fills all consult the same parent. A losing fill can be discarded;
        // canonical writes run with exclusive access in insert_state.
        if version & 1 != 0 ||
            epoch == u64::MAX ||
            self.version
                .compare_exchange(version, version + 1, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
        {
            return
        }
        fence(Ordering::Release);
        if self.epoch.load(Ordering::Relaxed) != epoch {
            self.tags[0].store(0, Ordering::Relaxed);
            self.tags[1].store(0, Ordering::Relaxed);
            self.epoch.store(epoch, Ordering::Relaxed);
        }
        let tags = self.tags.each_ref().map(|t| t.load(Ordering::Relaxed));
        // Keep at most one way for each tag, even on a fingerprint collision. Otherwise
        // a later update could leave an older copy of the same key in the other way.
        let way = tags
            .iter()
            .position(|&t| t == tag)
            .or_else(|| tags.iter().position(|&t| t == 0))
            .unwrap_or(((version >> 1) & 1) as usize);
        let collision = tags[way] != 0 && (tags[way] != tag || !self.matches(way, key));
        self.tags[way].store(tag, Ordering::Relaxed);
        for (word, bytes) in self.addresses[way].iter().zip(key.0.as_slice().as_chunks::<4>().0) {
            word.store(u32::from_ne_bytes(*bytes), Ordering::Relaxed);
        }
        for (word, bytes) in self.slots[way].key.iter().zip(key.1.as_slice().as_chunks::<8>().0) {
            word.store(u64::from_ne_bytes(*bytes), Ordering::Relaxed);
        }
        for (word, limb) in self.slots[way].value.iter().zip(value.as_limbs()) {
            word.store(*limb, Ordering::Relaxed);
        }
        // Publish all fields together. Saturation permanently marks this set busy rather
        // than allowing a reader to mistake a wrapped version for an unchanged one.
        self.version.store(version.saturating_add(2), Ordering::Release);
        if tags[way] == 0 {
            stats.increment_size();
        } else if collision {
            stats.collisions.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
#[repr(C)]
struct Slot {
    key: [AtomicU64; 4],
    value: [AtomicU64; 4],
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_concurrency::sync::thread;

    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn storage_layout() {
        assert_eq!(size_of::<Set>(), 192);
        assert_eq!(std::mem::offset_of!(Set, slots), 64);
    }

    #[reth_concurrency::test]
    fn both_ways_update_and_expire_together() {
        let set = Set::default();
        let stats = CacheStatsHandler::new(2);
        let first = (Address::ZERO, StorageKey::ZERO);
        let second = (Address::ZERO, StorageKey::with_last_byte(1));
        let third = (Address::with_last_byte(1), StorageKey::ZERO);
        assert_eq!(set.get(0, 1, &first), None);
        set.insert(0, 1, &first, StorageValue::ZERO, &stats);
        set.insert(0, 2, &second, StorageValue::MAX, &stats);
        set.insert(0, 1, &first, StorageValue::ONE, &stats);
        assert_eq!(set.get(0, 1, &first), Some(StorageValue::ONE));
        assert_eq!(set.get(0, 2, &second), Some(StorageValue::MAX));
        assert_eq!(stats.size(), 2);
        assert_eq!(stats.collisions(), 0);

        set.insert(0, 3, &third, StorageValue::ZERO, &stats);
        assert_eq!(stats.collisions(), 1);
        assert_eq!(set.get(0, 3, &third), Some(StorageValue::ZERO));
        assert_eq!(set.get(0, 2, &second), None);
        assert_eq!(set.get(1, 1, &first), None);
        set.insert(1, 1, &first, StorageValue::MAX, &stats);
        assert_eq!(set.get(1, 1, &first), Some(StorageValue::MAX));
        assert_eq!(set.get(1, 3, &third), None);
    }

    #[reth_concurrency::test]
    fn tag_collision_checks_every_key_byte() {
        let set = Set::default();
        let stats = CacheStatsHandler::new(2);
        let key = (Address::ZERO, StorageKey::ZERO);
        set.insert(0, 1, &key, StorageValue::MAX, &stats);
        for i in 0..52 {
            let mut other = key;
            if i < 20 {
                other.0[i] = 1;
            } else {
                other.1[i - 20] = 1;
            }
            assert_eq!(set.get(0, 1, &other), None);
        }
        let other = (Address::repeat_byte(1), StorageKey::repeat_byte(2));
        set.insert(0, 1, &other, StorageValue::ZERO, &stats);
        assert_eq!(set.get(0, 1, &other), Some(StorageValue::ZERO));
        assert_eq!(set.get(0, 1, &key), None);
        assert_eq!(stats.size(), 1);
        assert_eq!(stats.collisions(), 1);
    }

    #[reth_concurrency::test]
    fn failed_and_invalidated_fills_never_hit() {
        let cache = StorageCache::new(size_of::<Set>());
        let key = (Address::ZERO, StorageKey::ZERO);
        assert_eq!(cache.get_or_try_insert_with(key, || Err(7)), Err(7));
        assert_eq!(cache.get(&key), None);
        assert_eq!(
            cache.get_or_try_insert_with(key, || {
                cache.clear();
                Ok::<_, ()>(StorageValue::ONE)
            }),
            Ok(CachedStatus::NotCached(StorageValue::ONE))
        );
        assert_eq!(cache.get(&key), None);
        assert_eq!(cache.stats.size(), 0);
        cache.insert(key, StorageValue::MAX);
        assert_eq!(cache.get(&key), Some(StorageValue::MAX));
        cache.clear();
        assert_eq!(cache.stats.size(), 0);
        assert_eq!(cache.get(&key), None);
    }

    #[reth_concurrency::test]
    fn exhausted_counters_fail_closed() {
        let cache = StorageCache::new(size_of::<Set>());
        let key = (Address::ZERO, StorageKey::ZERO);
        let set = &cache.sets[0];
        set.version.store(u64::MAX - 1, Ordering::Relaxed);
        cache.insert(key, StorageValue::MAX);
        cache.insert(key, StorageValue::ZERO);
        assert_eq!(cache.get(&key), None);
        assert_eq!(set.version.load(Ordering::Relaxed), u64::MAX);

        let cache = StorageCache::new(size_of::<Set>());
        cache.insert(key, StorageValue::ONE);
        cache.epoch.store(u64::MAX - 1, Ordering::Relaxed);
        cache.clear();
        cache.clear();
        cache.insert(key, StorageValue::ZERO);
        assert_eq!(cache.get(&key), None);
        assert_eq!(cache.epoch.load(Ordering::Relaxed), u64::MAX);
    }

    #[reth_concurrency::test]
    fn concurrent_replacements_never_tear() {
        let set = Set::default();
        let stats = CacheStatsHandler::new(2);
        let key = (Address::ZERO, StorageKey::ZERO);
        let other = (Address::ZERO, StorageKey::with_last_byte(1));
        let a = StorageValue::from_limbs([1, 2, 3, 4]);
        let b = StorageValue::from_limbs([5, 6, 7, 8]);
        let iterations = if reth_concurrency::sync::IS_SIMULATED { 4 } else { 10_000 };
        set.insert(0, 1, &key, a, &stats);
        thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for _ in 0..iterations {
                    set.insert(0, 1, &other, StorageValue::ZERO, &stats);
                    set.insert(0, 1, &key, b, &stats);
                    set.insert(0, 1, &key, a, &stats);
                }
            });
            for _ in 0..iterations {
                if let Some(value) = set.get(0, 1, &key) {
                    assert!(value == a || value == b);
                }
            }
            writer.join().unwrap();
        });
        assert_eq!(set.get(0, 1, &key), Some(a));
    }
}
