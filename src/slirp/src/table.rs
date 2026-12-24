// Copyright 2026 The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Bounded idle-expiring lookup table shared by UDP, ICMP, DNS, and reassembly.

use std::{collections::BTreeMap, time::Duration};

/// Key/value pair evicted or removed from an [`IdleTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableEntry<K, V> {
    pub key: K,
    pub value: V,
}

/// Result of [`IdleTable::get_or_insert_with`].
pub struct GetOrInsert<'a, K, V> {
    pub value: &'a mut V,
    pub evicted: Option<TableEntry<K, V>>,
}

struct Timestamped<V> {
    value: V,
    last_touched: Duration,
}

/// Bounded map with oldest-timestamp eviction at capacity and caller-controlled
/// idle expiry (intentionally not a plain LRU).
///
/// Only [`Self::upsert`] and [`Self::get_mut_and_touch`] refresh
/// `last_touched`; [`Self::get`] and [`Self::get_or_insert_with`] leave it
/// unchanged so callers such as IPv4 reassembly get a fixed creation-time TTL.
/// Backed by [`BTreeMap`] for deterministic ordering with no extra dependency;
/// capacity eviction performs an `O(n)` oldest-timestamp scan (tie-broken by
/// smallest key) only when full.
pub struct IdleTable<K, V> {
    entries: BTreeMap<K, Timestamped<V>>,
    max_entries: usize,
    idle_timeout: Duration,
}

impl<K: Ord + Copy, V> IdleTable<K, V> {
    pub const fn new(max_entries: usize, idle_timeout: Duration) -> Self {
        assert!(max_entries > 0);
        Self { entries: BTreeMap::new(), max_entries, idle_timeout }
    }

    /// Inserts `value` or replaces the existing entry for `key`, refreshing
    /// `last_touched` to `now` in both cases. When inserting a new key at
    /// capacity, evicts and returns the oldest entry.
    pub fn upsert(&mut self, now: Duration, key: K, value: V) -> Option<TableEntry<K, V>> {
        if let Some(slot) = self.entries.get_mut(&key) {
            *slot = Timestamped { value, last_touched: now };
            return None;
        }
        let evicted = self.evict_if_full();
        self.entries.insert(key, Timestamped { value, last_touched: now });
        evicted
    }

    /// Returns a mutable reference to an existing entry without updating
    /// `last_touched`, or inserts a new entry stamped at `now` (evicting and
    /// returning the oldest entry when full).
    pub fn get_or_insert_with(
        &mut self,
        now: Duration,
        key: K,
        create: impl FnOnce() -> V,
    ) -> GetOrInsert<'_, K, V> {
        let evicted = if self.is_full() && !self.entries.contains_key(&key) {
            self.evict_if_full()
        } else {
            None
        };
        let slot = self
            .entries
            .entry(key)
            .or_insert_with(|| Timestamped { value: create(), last_touched: now });
        GetOrInsert { value: &mut slot.value, evicted }
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|slot| &slot.value)
    }

    pub fn get_mut_and_touch(&mut self, key: &K, now: Duration) -> Option<&mut V> {
        let slot = self.entries.get_mut(key)?;
        slot.last_touched = now;
        Some(&mut slot.value)
    }

    pub fn is_full(&self) -> bool {
        self.entries.len() >= self.max_entries
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.entries.remove(key).map(|slot| slot.value)
    }

    /// Removes and returns `key`'s value if it is present and its age at `now`
    /// is at least `idle_timeout`, avoiding a full-table scan on single-key lookups.
    pub fn remove_if_expired(&mut self, key: &K, now: Duration) -> Option<V> {
        let expired = self
            .entries
            .get(key)
            .is_some_and(|slot| now.saturating_sub(slot.last_touched) >= self.idle_timeout);
        if expired { self.remove(key) } else { None }
    }

    /// Lazily removes and yields entries matching `pred` in key order.
    ///
    /// Entries are removed only as the returned iterator is consumed; dropping
    /// it early leaves unvisited matching entries in the table.
    #[must_use = "entries are removed only as the iterator is consumed"]
    pub fn remove_where(
        &mut self,
        mut pred: impl FnMut(&K, &V) -> bool,
    ) -> impl Iterator<Item = TableEntry<K, V>> {
        self.entries
            .extract_if(.., move |k, slot| pred(k, &slot.value))
            .map(|(key, slot)| TableEntry { key, value: slot.value })
    }

    /// Lazily removes and yields entries in key order whose age at `now` is at
    /// least `idle_timeout`.
    ///
    /// Entries are removed only as the returned iterator is consumed; dropping
    /// it early leaves unvisited expired entries in the table.
    #[must_use = "entries are removed only as the iterator is consumed"]
    pub fn reap_expired(&mut self, now: Duration) -> impl Iterator<Item = TableEntry<K, V>> {
        let timeout = self.idle_timeout;
        self.entries
            .extract_if(.., move |_, slot| now.saturating_sub(slot.last_touched) >= timeout)
            .map(|(key, slot)| TableEntry { key, value: slot.value })
    }

    fn evict_if_full(&mut self) -> Option<TableEntry<K, V>> {
        if self.entries.len() < self.max_entries {
            return None;
        }
        let key = self.entries.iter().min_by_key(|(_, slot)| slot.last_touched).map(|(&k, _)| k)?;
        self.entries.remove(&key).map(|slot| TableEntry { key, value: slot.value })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_oldest_entry_when_capacity_reached() {
        let mut table = IdleTable::new(2, Duration::from_secs(30));
        assert_eq!(table.upsert(Duration::from_secs(1), 10u32, "a"), None);
        assert_eq!(table.upsert(Duration::from_secs(2), 20u32, "b"), None);
        assert_eq!(
            table.upsert(Duration::from_secs(3), 30u32, "c"),
            Some(TableEntry { key: 10, value: "a" })
        );
    }

    #[test]
    fn touch_prevents_expiration_during_reap() {
        let mut table = IdleTable::new(4, Duration::from_secs(10));
        table.upsert(Duration::from_secs(0), 1u32, "stale");
        table.upsert(Duration::from_secs(0), 2u32, "fresh");
        assert!(table.get_mut_and_touch(&2, Duration::from_secs(8)).is_some());

        let reaped: Vec<_> = table.reap_expired(Duration::from_secs(12)).collect();
        assert_eq!(reaped, vec![TableEntry { key: 1, value: "stale" }]);
    }

    #[test]
    fn get_or_insert_with_does_not_refresh_existing_entry() {
        let mut table = IdleTable::new(2, Duration::from_secs(10));
        let _ = table.get_or_insert_with(Duration::from_secs(0), 1u32, || "initial");
        let _ = table.get_or_insert_with(Duration::from_secs(8), 1u32, || "replaced");
        let reaped: Vec<_> = table.reap_expired(Duration::from_secs(10)).collect();
        assert_eq!(reaped, vec![TableEntry { key: 1, value: "initial" }]);
    }

    #[test]
    fn get_or_insert_with_on_full_table_preserves_existing_and_evicts_oldest_for_new() {
        let mut table = IdleTable::new(2, Duration::from_secs(10));
        assert!(table.get_or_insert_with(Duration::from_secs(1), 1u32, || "a").evicted.is_none());
        assert!(table.get_or_insert_with(Duration::from_secs(2), 2u32, || "b").evicted.is_none());

        let hit = table.get_or_insert_with(Duration::from_secs(3), 1u32, || "ignored");
        assert_eq!(*hit.value, "a");
        assert_eq!(hit.evicted, None);

        let inserted = table.get_or_insert_with(Duration::from_secs(4), 3u32, || "c");
        assert_eq!(*inserted.value, "c");
        assert_eq!(inserted.evicted, Some(TableEntry { key: 1, value: "a" }));
    }

    #[test]
    fn remove_if_expired_checks_timeout_boundary_and_missing_key() {
        let mut table = IdleTable::new(2, Duration::from_secs(10));
        table.upsert(Duration::from_secs(5), 1u32, "a");
        assert_eq!(table.remove_if_expired(&99, Duration::from_secs(20)), None);
        assert_eq!(
            table.remove_if_expired(&1, Duration::from_secs(15) - Duration::from_nanos(1)),
            None
        );
        assert_eq!(table.get(&1), Some(&"a"));
        assert_eq!(table.remove_if_expired(&1, Duration::from_secs(15)), Some("a"));
        assert_eq!(table.get(&1), None);
    }
}
