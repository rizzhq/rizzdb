//! Shared deterministic open-addressing H2-tag hash table core (`ADR-0011`, `ADR-0113`).
//!
//! Used by both [`crate::hash::FxMap`] (infallible `Vec` backing) and
//! [`crate::memory::collections::TrackedHashMap`] (fallible memory-budgeted [`TrackedVec`]
//! backing) so probing, rehashing, tombstone handling, and drop-safe draining live in one place.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::borrow::Borrow;
use core::fmt;
use core::hash::Hash;

use crate::error::{Error, Result};
use crate::hash::{FxHash, TableHash};
use crate::memory::TrackedVec;

pub(crate) const CTRL_EMPTY: u8 = 0x00;
pub(crate) const CTRL_TOMBSTONE: u8 = 0x01;
pub(crate) const CTRL_OCCUPIED_BIT: u8 = 0x80;
pub(crate) const MIN_TABLE_CAP: usize = 8;

#[inline]
pub(crate) const fn h2_tag(hash: u64) -> u8 {
    CTRL_OCCUPIED_BIT | ((hash >> 57) as u8)
}

#[inline]
pub(crate) const fn max_load_for_cap(cap: usize) -> usize {
    // Overflow-free `floor(cap * 7 / 10)` keeps average probe lengths <= ~1.2 slots.
    (cap / 10) * 7 + ((cap % 10) * 7) / 10
}

#[inline]
pub(crate) fn capacity_for_entries(entries: usize) -> Option<usize> {
    if entries == 0 {
        return Some(0);
    }
    let min_buckets = entries.checked_mul(10)?.div_ceil(7).max(MIN_TABLE_CAP);
    min_buckets.checked_next_power_of_two()
}

/// Backing control-byte buffer used by [`OpenTable`] (`Vec<u8>` or [`TrackedVec<u8>`]).
pub(crate) trait CtrlBuf {
    fn ctrl_len(&self) -> usize;
    fn ctrl_slice(&self) -> &[u8];
    fn ctrl_mut_slice(&mut self) -> &mut [u8];
    fn check_cancel(&self) -> Result<()> {
        Ok(())
    }
}

impl CtrlBuf for Vec<u8> {
    #[inline]
    fn ctrl_len(&self) -> usize {
        self.len()
    }

    #[inline]
    fn ctrl_slice(&self) -> &[u8] {
        self.as_slice()
    }

    #[inline]
    fn ctrl_mut_slice(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl CtrlBuf for TrackedVec<u8> {
    #[inline]
    fn ctrl_len(&self) -> usize {
        self.len()
    }

    #[inline]
    fn ctrl_slice(&self) -> &[u8] {
        self.as_slice()
    }

    #[inline]
    fn ctrl_mut_slice(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }

    #[inline]
    fn check_cancel(&self) -> Result<()> {
        TrackedVec::check_cancel(self)
    }
}

/// Backing slot buffer used by [`OpenTable`] (`Vec<Option<(K, V)>>` or
/// [`TrackedVec<Option<(K, V)>>`]).
pub(crate) trait SlotBuf {
    type Key;
    type Val;

    fn slots_slice(&self) -> &[Option<(Self::Key, Self::Val)>];
    fn slots_mut_slice(&mut self) -> &mut [Option<(Self::Key, Self::Val)>];
}

impl<K, V> SlotBuf for Vec<Option<(K, V)>> {
    type Key = K;
    type Val = V;

    #[inline]
    fn slots_slice(&self) -> &[Option<(K, V)>] {
        self.as_slice()
    }

    #[inline]
    fn slots_mut_slice(&mut self) -> &mut [Option<(K, V)>] {
        self.as_mut_slice()
    }
}

impl<K, V> SlotBuf for TrackedVec<Option<(K, V)>> {
    type Key = K;
    type Val = V;

    #[inline]
    fn slots_slice(&self) -> &[Option<(K, V)>] {
        self.as_slice()
    }

    #[inline]
    fn slots_mut_slice(&mut self) -> &mut [Option<(K, V)>] {
        self.as_mut_slice()
    }
}

/// Shared open-addressing H2-tag hash table state parameterized over its backing buffers and
/// monomorphized [`TableHash`] strategy (`FxHash` is zero-sized).
#[derive(Clone)]
pub(crate) struct OpenTable<Ctrl, Slots, H = FxHash> {
    pub(crate) ctrl: Ctrl,
    pub(crate) slots: Slots,
    pub(crate) len: usize,
    pub(crate) tombstones: usize,
    pub(crate) hasher: H,
}

impl<K, V, H> OpenTable<Vec<u8>, Vec<Option<(K, V)>>, H> {
    #[inline]
    #[must_use]
    pub(crate) const fn from_empty_parts_const(hasher: H) -> Self {
        Self {
            ctrl: Vec::new(),
            slots: Vec::new(),
            len: 0,
            tombstones: 0,
            hasher,
        }
    }
}

impl<K, V> OpenTable<Vec<u8>, Vec<Option<(K, V)>>, FxHash> {
    #[inline]
    #[must_use]
    pub(crate) const fn new_vec() -> Self {
        Self::from_empty_parts_const(FxHash)
    }
}

impl<Ctrl, Slots, H> OpenTable<Ctrl, Slots, H> {
    #[inline]
    #[must_use]
    pub(crate) fn from_empty_parts(ctrl: Ctrl, slots: Slots, hasher: H) -> Self {
        Self {
            ctrl,
            slots,
            len: 0,
            tombstones: 0,
            hasher,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<Ctrl, Slots, H> OpenTable<Ctrl, Slots, H>
where
    Ctrl: CtrlBuf,
    Slots: SlotBuf,
{
    #[inline]
    #[must_use]
    pub(crate) fn bucket_count(&self) -> usize {
        self.ctrl.ctrl_len()
    }

    #[inline]
    #[must_use]
    pub(crate) fn capacity(&self) -> usize {
        max_load_for_cap(self.ctrl.ctrl_len())
    }

    pub(crate) fn clear(&mut self) {
        self.ctrl.ctrl_mut_slice().fill(CTRL_EMPTY);
        for slot in self.slots.slots_mut_slice() {
            *slot = None;
        }
        self.len = 0;
        self.tombstones = 0;
    }

    pub(crate) fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&Slots::Key, &mut Slots::Val) -> bool,
    {
        let ctrl = self.ctrl.ctrl_mut_slice();
        let slots = self.slots.slots_mut_slice();
        for i in 0..ctrl.len() {
            if (ctrl[i] & CTRL_OCCUPIED_BIT) != 0
                && let Some((k, v)) = slots[i].as_mut()
                && !predicate(k, v)
            {
                slots[i] = None;
                ctrl[i] = CTRL_TOMBSTONE;
                self.len -= 1;
                self.tombstones += 1;
            }
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Slots::Key, &Slots::Val)> {
        self.slots
            .slots_slice()
            .iter()
            .filter_map(|slot| slot.as_ref().map(|(k, v)| (k, v)))
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&Slots::Key, &mut Slots::Val)> {
        self.slots
            .slots_mut_slice()
            .iter_mut()
            .filter_map(|slot| slot.as_mut().map(|(k, v)| (&*k, v)))
    }

    pub(crate) fn iter_exact(&self) -> TableIter<'_, Slots::Key, Slots::Val> {
        TableIter {
            inner: self.slots.slots_slice().iter(),
            remaining: self.len,
        }
    }

    pub(crate) fn iter_mut_exact(&mut self) -> TableIterMut<'_, Slots::Key, Slots::Val> {
        TableIterMut {
            inner: self.slots.slots_mut_slice().iter_mut(),
            remaining: self.len,
        }
    }

    pub(crate) fn drain(&mut self) -> TableDrain<'_, Slots::Key, Slots::Val> {
        let remaining = self.len;
        self.ctrl.ctrl_mut_slice().fill(CTRL_EMPTY);
        self.len = 0;
        self.tombstones = 0;
        TableDrain {
            slots: self.slots.slots_mut_slice(),
            idx: 0,
            remaining,
        }
    }

    #[inline]
    pub(crate) fn slot_ref(&self, idx: usize) -> Option<&(Slots::Key, Slots::Val)> {
        self.slots.slots_slice()[idx].as_ref()
    }

    #[inline]
    pub(crate) fn slot_mut(&mut self, idx: usize) -> Option<&mut (Slots::Key, Slots::Val)> {
        self.slots.slots_mut_slice()[idx].as_mut()
    }

    pub(crate) fn remove_at(&mut self, idx: usize) -> Option<(Slots::Key, Slots::Val)> {
        self.ctrl.ctrl_mut_slice()[idx] = CTRL_TOMBSTONE;
        self.len -= 1;
        self.tombstones += 1;
        self.slots.slots_mut_slice()[idx].take()
    }

    /// Computes the target power-of-two bucket count for inserting `additional` more entries:
    /// - `Ok(None)`: current table already has room (including `cap == 0 && additional == 0`).
    /// - `Ok(Some(new_cap))`: rehash to `new_cap >= MIN_TABLE_CAP`.
    /// - `Err(Error::MemoryBudgetExceeded)`: `self.len + additional` overflows addressable capacity.
    pub(crate) fn target_rehash_cap(&self, additional: usize) -> Result<Option<usize>> {
        let cap = self.ctrl.ctrl_len();
        if additional == 0 && cap == 0 {
            return Ok(None);
        }
        let needed_live = self
            .len
            .checked_add(additional)
            .ok_or(Error::MemoryBudgetExceeded {
                used: usize::MAX,
                budget: 0,
            })?;
        let needed_used = needed_live.saturating_add(self.tombstones);
        if cap > 0 && needed_used <= max_load_for_cap(cap) {
            return Ok(None);
        }
        let mut new_cap = capacity_for_entries(needed_live).ok_or(Error::MemoryBudgetExceeded {
            used: needed_live,
            budget: 0,
        })?;
        if cap > 0 && needed_live > cap / 2 {
            let doubled = cap.checked_mul(2).ok_or(Error::MemoryBudgetExceeded {
                used: needed_live,
                budget: 0,
            })?;
            new_cap = new_cap.max(doubled);
        } else if cap > 0 {
            // Tombstone-heavy table: rehash in place at same capacity to purge tombstones.
            new_cap = new_cap.max(cap);
        }
        Ok(Some(new_cap))
    }

    pub(crate) fn fmt_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result
    where
        Slots::Key: fmt::Debug,
        Slots::Val: fmt::Debug,
    {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<Ctrl, Slots, H> OpenTable<Ctrl, Slots, H>
where
    Ctrl: CtrlBuf,
    Slots: SlotBuf,
    Slots::Key: Hash + Eq,
    H: TableHash,
{
    pub(crate) fn find_slot<Q>(&self, key: &Q) -> Option<usize>
    where
        Slots::Key: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let cap = self.ctrl.ctrl_len();
        if cap == 0 || self.len == 0 {
            return None;
        }
        let hash = self.hasher.hash_key(key);
        let tag = h2_tag(hash);
        let mask = cap - 1;
        let ctrl = self.ctrl.ctrl_slice();
        let slots = self.slots.slots_slice();
        let mut idx = (hash as usize) & mask;
        for _ in 0..cap {
            let c = ctrl[idx];
            if c == CTRL_EMPTY {
                return None;
            }
            if c == tag
                && let Some((k, _)) = slots[idx].as_ref()
                && k.borrow() == key
            {
                return Some(idx);
            }
            idx = (idx + 1) & mask;
        }
        None
    }

    /// Infallibly moves all live entries from `self` into pre-allocated `new_ctrl` + `new_slots`.
    pub(crate) fn install_rehashed(&mut self, mut new_ctrl: Ctrl, mut new_slots: Slots) {
        let mask = new_ctrl.ctrl_len() - 1;
        let ctrl_slice = new_ctrl.ctrl_mut_slice();
        let slots_slice = new_slots.slots_mut_slice();
        for slot in self.slots.slots_mut_slice() {
            let Some((k, v)) = slot.take() else {
                continue;
            };
            let hash = self.hasher.hash_key(&k);
            let tag = h2_tag(hash);
            let mut idx = (hash as usize) & mask;
            while ctrl_slice[idx] != CTRL_EMPTY {
                idx = (idx + 1) & mask;
            }
            ctrl_slice[idx] = tag;
            slots_slice[idx] = Some((k, v));
        }
        self.ctrl = new_ctrl;
        self.slots = new_slots;
        self.tombstones = 0;
    }

    /// Moves all live entries from `self` into pre-allocated `new_ctrl` + `new_slots`, polling
    /// `new_ctrl.check_cancel()` every 256 slot or probe steps. On cancellation, drops unmoved
    /// entries and resets `ctrl`/`len`/`tombstones` so the table stays empty and consistent while
    /// `new_ctrl`/`new_slots` drop cleanly.
    pub(crate) fn install_rehashed_cancellable(
        &mut self,
        mut new_ctrl: Ctrl,
        mut new_slots: Slots,
    ) -> Result<()> {
        let mask = new_ctrl.ctrl_len() - 1;
        let old_slots = self.slots.slots_mut_slice();
        let mut steps = 0usize;
        for slot_idx in 0..old_slots.len() {
            if (steps & 0xff) == 0
                && let Err(e) = new_ctrl.check_cancel()
            {
                for rem in &mut old_slots[slot_idx..] {
                    *rem = None;
                }
                self.ctrl.ctrl_mut_slice().fill(CTRL_EMPTY);
                self.len = 0;
                self.tombstones = 0;
                return Err(e);
            }
            steps = steps.wrapping_add(1);
            let Some((k, v)) = old_slots[slot_idx].take() else {
                continue;
            };
            let hash = self.hasher.hash_key(&k);
            let tag = h2_tag(hash);
            let mut idx = (hash as usize) & mask;
            while new_ctrl.ctrl_slice()[idx] != CTRL_EMPTY {
                if (steps & 0xff) == 0
                    && let Err(e) = new_ctrl.check_cancel()
                {
                    drop((k, v));
                    for rem in &mut old_slots[slot_idx + 1..] {
                        *rem = None;
                    }
                    self.ctrl.ctrl_mut_slice().fill(CTRL_EMPTY);
                    self.len = 0;
                    self.tombstones = 0;
                    return Err(e);
                }
                steps = steps.wrapping_add(1);
                idx = (idx + 1) & mask;
            }
            new_ctrl.ctrl_mut_slice()[idx] = tag;
            new_slots.slots_mut_slice()[idx] = Some((k, v));
        }
        self.ctrl = new_ctrl;
        self.slots = new_slots;
        self.tombstones = 0;
        Ok(())
    }

    /// Finds an empty or tombstone slot for `key` (assumed absent and capacity already reserved).
    fn find_insert_slot(&self, key: &Slots::Key) -> (usize, u8, bool) {
        let cap = self.ctrl.ctrl_len();
        debug_assert!(cap > 0);
        let hash = self.hasher.hash_key(key);
        let tag = h2_tag(hash);
        let mask = cap - 1;
        let ctrl = self.ctrl.ctrl_slice();
        let mut idx = (hash as usize) & mask;
        let mut first_tombstone: Option<usize> = None;
        for _ in 0..cap {
            let c = ctrl[idx];
            if c == CTRL_EMPTY {
                return match first_tombstone {
                    Some(t) => (t, tag, true),
                    None => (idx, tag, false),
                };
            }
            if c == CTRL_TOMBSTONE && first_tombstone.is_none() {
                first_tombstone = Some(idx);
            }
            idx = (idx + 1) & mask;
        }
        let dst = first_tombstone.expect("capacity reserved");
        (dst, tag, true)
    }

    /// Inserts `(key, value)` into an already-reserved table where `key` is known absent,
    /// returning the chosen bucket index.
    pub(crate) fn insert_new_within_capacity(
        &mut self,
        key: Slots::Key,
        value: Slots::Val,
    ) -> usize {
        let (dst, tag, reused_tombstone) = self.find_insert_slot(&key);
        if reused_tombstone {
            self.tombstones -= 1;
        }
        self.ctrl.ctrl_mut_slice()[dst] = tag;
        self.slots.slots_mut_slice()[dst] = Some((key, value));
        self.len += 1;
        dst
    }

    #[inline]
    pub(crate) fn get<Q>(&self, key: &Q) -> Option<&Slots::Val>
    where
        Slots::Key: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.slot_ref(idx).map(|(_, v)| v)
    }

    #[inline]
    pub(crate) fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut Slots::Val>
    where
        Slots::Key: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.slot_mut(idx).map(|(_, v)| v)
    }

    #[inline]
    pub(crate) fn get_key_value<Q>(&self, key: &Q) -> Option<(&Slots::Key, &Slots::Val)>
    where
        Slots::Key: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.slot_ref(idx).map(|(k, v)| (k, v))
    }

    #[inline]
    pub(crate) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        Slots::Key: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.find_slot(key).is_some()
    }

    #[inline]
    pub(crate) fn remove<Q>(&mut self, key: &Q) -> Option<Slots::Val>
    where
        Slots::Key: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.remove_entry(key).map(|(_, v)| v)
    }

    pub(crate) fn remove_entry<Q>(&mut self, key: &Q) -> Option<(Slots::Key, Slots::Val)>
    where
        Slots::Key: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.remove_at(idx)
    }

    pub(crate) fn eq_table(&self, other: &Self) -> bool
    where
        Slots::Val: PartialEq,
    {
        self.len == other.len && self.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}

/// Shared slot-taking loop used by owned deterministic table iterators.
#[inline]
pub(crate) fn next_slot_owned<K, V>(
    slots: &mut [Option<(K, V)>],
    idx: &mut usize,
    remaining: &mut usize,
) -> Option<(K, V)> {
    if *remaining == 0 {
        return None;
    }
    while *idx < slots.len() {
        let cur = *idx;
        *idx += 1;
        if let Some(pair) = slots[cur].take() {
            *remaining -= 1;
            return Some(pair);
        }
    }
    None
}

/// Drop-safe draining iterator over an open-addressing hash map.
pub struct TableDrain<'a, K, V> {
    slots: &'a mut [Option<(K, V)>],
    idx: usize,
    remaining: usize,
}

impl<K, V> Iterator for TableDrain<'_, K, V> {
    type Item = (K, V);

    fn next(&mut self) -> Option<(K, V)> {
        next_slot_owned(self.slots, &mut self.idx, &mut self.remaining)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for TableDrain<'_, K, V> {}

impl<K, V> Drop for TableDrain<'_, K, V> {
    fn drop(&mut self) {
        if self.remaining == 0 {
            return;
        }
        for slot in &mut self.slots[self.idx..] {
            let _ = slot.take();
        }
    }
}

/// Borrowing deterministic iterator over an open-addressing hash map.
pub struct TableIter<'a, K, V> {
    inner: core::slice::Iter<'a, Option<(K, V)>>,
    remaining: usize,
}

impl<'a, K, V> Iterator for TableIter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        if let Some((k, v)) = self.inner.by_ref().flatten().next() {
            self.remaining -= 1;
            return Some((k, v));
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for TableIter<'_, K, V> {}

/// Mutable borrowing deterministic iterator over an open-addressing hash map.
pub struct TableIterMut<'a, K, V> {
    inner: core::slice::IterMut<'a, Option<(K, V)>>,
    remaining: usize,
}

impl<'a, K, V> Iterator for TableIterMut<'a, K, V> {
    type Item = (&'a K, &'a mut V);

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        if let Some((k, v)) = self.inner.by_ref().flatten().next() {
            self.remaining -= 1;
            return Some((&*k, v));
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for TableIterMut<'_, K, V> {}

/// Generates the shared query/iteration/removal/trait delegation methods for an
/// [`OpenTable`]-backed deterministic map (`FxMap` or `TrackedHashMap`).
macro_rules! impl_open_map_common {
    (
        map = $map:ident,
        into_iter = $into_iter:ident,
        iter = $iter:ident,
        iter_mut = $iter_mut:ident,
        drain = $drain:ident,
        slots_wrap = $slots_wrap:ident,
        doc_name = $doc_name:literal
    ) => {
        impl<K, V> $map<K, V> {
            /// Number of live entries.
            #[inline]
            #[must_use]
            pub fn len(&self) -> usize {
                self.table.len()
            }

            /// Whether the map has zero live entries.
            #[inline]
            #[must_use]
            pub fn is_empty(&self) -> bool {
                self.table.is_empty()
            }

            /// Maximum entries the current table can hold before rehashing.
            #[inline]
            #[must_use]
            pub fn capacity(&self) -> usize {
                self.table.capacity()
            }

            /// Clears all entries without releasing backing capacity.
            #[inline]
            pub fn clear(&mut self) {
                self.table.clear();
            }

            /// Retains only entries satisfying `predicate`.
            #[inline]
            pub fn retain<F>(&mut self, predicate: F)
            where
                F: FnMut(&K, &mut V) -> bool,
            {
                self.table.retain(predicate);
            }

            /// Deterministic iterator over `(&K, &V)` pairs in bucket order.
            #[inline]
            pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
                self.table.iter()
            }

            /// Deterministic iterator over `(&K, &mut V)` pairs in bucket order.
            #[inline]
            pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
                self.table.iter_mut()
            }

            /// Deterministic iterator over keys.
            #[inline]
            pub fn keys(&self) -> impl Iterator<Item = &K> {
                self.iter().map(|(k, _)| k)
            }

            /// Deterministic iterator over values.
            #[inline]
            pub fn values(&self) -> impl Iterator<Item = &V> {
                self.iter().map(|(_, v)| v)
            }

            /// Deterministic iterator over mutable values.
            #[inline]
            pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
                self.iter_mut().map(|(_, v)| v)
            }

            /// Drains all entries in deterministic bucket order while retaining backing capacity.
            ///
            /// Dropping the returned iterator early still clears all remaining entries so the map
            /// stays empty and consistent.
            #[inline]
            pub fn drain(&mut self) -> $drain<'_, K, V> {
                self.table.drain()
            }
        }

        impl<K: Hash + Eq, V> $map<K, V> {
            /// Returns a reference to the value corresponding to `key`.
            #[inline]
            #[must_use]
            pub fn get<Q>(&self, key: &Q) -> Option<&V>
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.table.get(key)
            }

            /// Returns a mutable reference to the value corresponding to `key`.
            #[inline]
            #[must_use]
            pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.table.get_mut(key)
            }

            /// Returns the stored `(key, value)` pair for `key`.
            #[inline]
            #[must_use]
            pub fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.table.get_key_value(key)
            }

            /// Returns whether `key` is present in the map.
            #[inline]
            #[must_use]
            pub fn contains_key<Q>(&self, key: &Q) -> bool
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.table.contains_key(key)
            }

            /// Removes `key` from the map and returns its value, if present.
            #[inline]
            pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.table.remove(key)
            }

            /// Removes `key` from the map and returns `(key, value)`, if present.
            #[inline]
            pub fn remove_entry<Q>(&mut self, key: &Q) -> Option<(K, V)>
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.table.remove_entry(key)
            }
        }

        impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for $map<K, V> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.table.fmt_debug(f)
            }
        }

        impl<K: Hash + Eq, V: PartialEq> PartialEq for $map<K, V> {
            fn eq(&self, other: &Self) -> bool {
                self.table.eq_table(&other.table)
            }
        }

        impl<K: Hash + Eq, V: Eq> Eq for $map<K, V> {}

        #[doc = concat!("Owned deterministic iterator over a [`", $doc_name, "`].")]
        pub struct $into_iter<K, V> {
            slots: $slots_wrap<Option<(K, V)>>,
            idx: usize,
            remaining: usize,
        }

        impl<K, V> Iterator for $into_iter<K, V> {
            type Item = (K, V);

            fn next(&mut self) -> Option<(K, V)> {
                crate::open_table::next_slot_owned(
                    self.slots.as_mut_slice(),
                    &mut self.idx,
                    &mut self.remaining,
                )
            }

            fn size_hint(&self) -> (usize, Option<usize>) {
                (self.remaining, Some(self.remaining))
            }
        }

        impl<K, V> ExactSizeIterator for $into_iter<K, V> {}

        impl<K, V> IntoIterator for $map<K, V> {
            type Item = (K, V);
            type IntoIter = $into_iter<K, V>;

            fn into_iter(self) -> Self::IntoIter {
                $into_iter {
                    slots: self.table.slots,
                    idx: 0,
                    remaining: self.table.len,
                }
            }
        }

        impl<'a, K, V> IntoIterator for &'a $map<K, V> {
            type Item = (&'a K, &'a V);
            type IntoIter = $iter<'a, K, V>;

            fn into_iter(self) -> Self::IntoIter {
                self.table.iter_exact()
            }
        }

        impl<'a, K, V> IntoIterator for &'a mut $map<K, V> {
            type Item = (&'a K, &'a mut V);
            type IntoIter = $iter_mut<'a, K, V>;

            fn into_iter(self) -> Self::IntoIter {
                self.table.iter_mut_exact()
            }
        }
    };
}

/// Generates the shared query/iteration/removal/trait delegation methods for a map-backed
/// deterministic set (`FxSet` or `TrackedHashSet`).
macro_rules! impl_open_set_common {
    (
        set = $set:ident,
        into_iter = $into_iter:ident,
        map_into_iter = $map_into_iter:ident,
        doc_name = $doc_name:literal
    ) => {
        impl<K> $set<K> {
            /// Number of elements in the set.
            #[inline]
            #[must_use]
            pub fn len(&self) -> usize {
                self.map.len()
            }

            /// Whether the set is empty.
            #[inline]
            #[must_use]
            pub fn is_empty(&self) -> bool {
                self.map.is_empty()
            }

            /// Maximum elements held before rehashing.
            #[inline]
            #[must_use]
            pub fn capacity(&self) -> usize {
                self.map.capacity()
            }

            /// Clears all elements without releasing backing capacity.
            #[inline]
            pub fn clear(&mut self) {
                self.map.clear();
            }

            /// Retains only elements satisfying `predicate`.
            pub fn retain<F>(&mut self, mut predicate: F)
            where
                F: FnMut(&K) -> bool,
            {
                self.map.retain(|k, ()| predicate(k));
            }

            /// Deterministic iterator over elements in bucket order.
            #[inline]
            pub fn iter(&self) -> impl Iterator<Item = &K> {
                self.map.keys()
            }
        }

        impl<K: Hash + Eq> $set<K> {
            /// Whether `value` is present in the set.
            #[inline]
            #[must_use]
            pub fn contains<Q>(&self, value: &Q) -> bool
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.map.contains_key(value)
            }

            /// Returns a reference to the stored element matching `value`, if present.
            #[inline]
            #[must_use]
            pub fn get<Q>(&self, value: &Q) -> Option<&K>
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.map.get_key_value(value).map(|(k, ())| k)
            }

            /// Removes `value` from the set; returns `true` if it was present.
            #[inline]
            pub fn remove<Q>(&mut self, value: &Q) -> bool
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.map.remove(value).is_some()
            }

            /// Removes and returns the stored element equal to `value`, if present.
            #[inline]
            pub fn take<Q>(&mut self, value: &Q) -> Option<K>
            where
                K: Borrow<Q>,
                Q: Hash + Eq + ?Sized,
            {
                self.map.remove_entry(value).map(|(k, ())| k)
            }
        }

        impl<K: fmt::Debug> fmt::Debug for $set<K> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_set().entries(self.iter()).finish()
            }
        }

        impl<K: Hash + Eq> PartialEq for $set<K> {
            fn eq(&self, other: &Self) -> bool {
                self.map == other.map
            }
        }

        impl<K: Hash + Eq> Eq for $set<K> {}

        #[doc = concat!("Owned deterministic iterator over a [`", $doc_name, "`].")]
        pub struct $into_iter<K>($map_into_iter<K, ()>);

        impl<K> Iterator for $into_iter<K> {
            type Item = K;

            #[inline]
            fn next(&mut self) -> Option<K> {
                self.0.next().map(|(k, ())| k)
            }

            #[inline]
            fn size_hint(&self) -> (usize, Option<usize>) {
                self.0.size_hint()
            }
        }

        impl<K> ExactSizeIterator for $into_iter<K> {}

        impl<K> IntoIterator for $set<K> {
            type Item = K;
            type IntoIter = $into_iter<K>;

            fn into_iter(self) -> Self::IntoIter {
                $into_iter(self.map.into_iter())
            }
        }
    };
}

pub(crate) use impl_open_map_common;
pub(crate) use impl_open_set_common;
