//! Safe fallible allocator-backed collections (`ADR-0113`, `ADR-0011`):
//! - [`TrackedString`]: UTF-8 string backed by [`TrackedVec<u8>`].
//! - [`TrackedHashMap`] / [`TrackedHashSet`]: deterministic fixed-seed open-addressing hash tables
//!   backed by [`TrackedVec`] with exact byte accounting and OOM-safe rollback.
//! - [`TrackedArc`]: reference-counted shared payload with exact `Arc` heap reservation + optional
//!   extra payload accounting.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::sync::Arc;
use core::borrow::Borrow;
use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::Deref;

use crate::ctx::SharedResources;
use crate::error::Result;
use crate::hash::fx_hash_one;

use super::alloc::{TrackedUtf8, TrackedVec};
use super::{MemoryClass, MemoryGuard, MemoryManager};

// ---------------------------------------------------------------------------
// TrackedString (safe UTF-8 wrapper over TrackedVec<u8>)
// ---------------------------------------------------------------------------

/// A UTF-8 string backed by a bounded per-collection [`TrackedVec<u8>`] (`ADR-0113`).
///
/// Only fallible growth operations are exposed (`try_with_capacity`, `try_from_str`, `try_reserve`,
/// `try_push`, `try_push_str`, `try_push_str_or_full`, `try_clone`), so budget exhaustion cleanly
/// returns [`crate::Error::MemoryBudgetExceeded`] (or `Ok(false)` on spillable variants) without
/// aborting the process.
pub struct TrackedString {
    inner: TrackedUtf8,
}

impl TrackedString {
    /// Creates an empty string bounded by `manager` / `class`.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            inner: TrackedUtf8::from_empty(TrackedVec::new(manager, class)),
        }
    }

    /// Creates an empty string bounded by a statement's [`SharedResources`].
    #[must_use]
    pub fn new_query(res: SharedResources) -> Self {
        Self {
            inner: TrackedUtf8::from_empty(TrackedVec::new_query(res)),
        }
    }

    /// Creates an empty unbounded tracked string.
    #[must_use]
    pub fn new_unbounded() -> Self {
        Self {
            inner: TrackedUtf8::from_empty(TrackedVec::new_unbounded()),
        }
    }

    /// Creates a string with at least `capacity` bytes reserved against `manager` / `class`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::MemoryBudgetExceeded`] when reserving `capacity` exceeds budget.
    pub fn try_with_capacity(
        capacity: usize,
        manager: Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<Self> {
        Ok(Self {
            inner: TrackedUtf8::from_empty(TrackedVec::try_with_capacity(
                capacity, manager, class,
            )?),
        })
    }

    /// Creates a query-bounded string with at least `capacity` bytes reserved against `res`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_with_capacity_query(capacity: usize, res: SharedResources) -> Result<Self> {
        Ok(Self {
            inner: TrackedUtf8::from_empty(TrackedVec::try_with_capacity_query(capacity, res)?),
        })
    }

    /// Allocates a [`TrackedString`] copying `s` under `manager` / `class`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::MemoryBudgetExceeded`] if reserving `s.len()` bytes fails.
    pub fn try_from_str(s: &str, manager: Arc<MemoryManager>, class: MemoryClass) -> Result<Self> {
        let mut out = Self::try_with_capacity(s.len(), manager, class)?;
        out.try_push_str(s)?;
        Ok(out)
    }

    /// Allocates a query-bounded [`TrackedString`] copying `s` under `res`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_from_str_query(s: &str, res: SharedResources) -> Result<Self> {
        let mut out = Self::try_with_capacity_query(s.len(), res)?;
        out.try_push_str(s)?;
        Ok(out)
    }

    /// Validates `bytes` as UTF-8 and wraps it without reallocating.
    ///
    /// # Errors
    ///
    /// Returns the original `bytes` and UTF-8 error when `bytes` is not valid UTF-8.
    pub fn try_from_utf8(
        bytes: TrackedVec<u8>,
    ) -> core::result::Result<Self, (TrackedVec<u8>, core::str::Utf8Error)> {
        TrackedUtf8::from_utf8(bytes).map(|inner| Self { inner })
    }

    /// Reserves capacity for at least `additional` more bytes.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_reserve(&mut self, additional: usize) -> Result<()> {
        self.inner.try_reserve(additional)
    }

    /// Reserves exact capacity for `additional` more bytes.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_reserve_exact(&mut self, additional: usize) -> Result<()> {
        self.inner.try_reserve_exact(additional)
    }

    /// Reserves capacity for `additional` bytes if budget permits; returns `Ok(false)` if full.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] when cancelled.
    #[inline]
    pub fn try_reserve_or_full(&mut self, additional: usize) -> Result<bool> {
        self.inner.try_reserve_or_full(additional)
    }

    /// Appends one UTF-8 scalar value fallibly.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_push(&mut self, ch: char) -> Result<()> {
        let mut buf = [0u8; 4];
        self.inner.try_push_str(ch.encode_utf8(&mut buf))
    }

    /// Appends `s` fallibly.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_push_str(&mut self, s: &str) -> Result<()> {
        self.inner.try_push_str(s)
    }

    /// Appends `s` if budget permits; returns `Ok(false)` (unchanged) if budget is full.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] when cancelled.
    #[inline]
    pub fn try_push_str_or_full(&mut self, s: &str) -> Result<bool> {
        self.inner.try_push_str_or_full(s)
    }

    /// Fallibly clones `self` under the same budget ledger.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            inner: self.inner.try_clone()?,
        })
    }

    /// String slice view.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.inner.as_str()
    }

    /// Underlying UTF-8 byte slice.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.inner.as_bytes()
    }

    /// Length in UTF-8 bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the string is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.len() == 0
    }

    /// Backing capacity in bytes.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// Exact heap bytes accounted by the backing allocation.
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.inner.allocated_bytes()
    }

    /// Clears the string without releasing backing capacity.
    #[inline]
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Shortens the string to `new_len` bytes (panicking if `new_len` is not a char boundary).
    #[inline]
    pub fn truncate(&mut self, new_len: usize) {
        self.inner.truncate(new_len);
    }

    /// Removes and returns the last character, or `None` if empty.
    #[inline]
    pub fn pop(&mut self) -> Option<char> {
        self.inner.pop()
    }

    /// Shrinks backing capacity to fit `self.len()`, releasing excess bytes.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.inner.shrink_to_fit();
    }

    /// Clears all characters and releases the entire backing allocation immediately.
    #[inline]
    pub fn clear_and_release(&mut self) {
        self.inner.clear_and_release();
    }

    /// Consumes the string and returns its underlying [`TrackedVec<u8>`].
    #[inline]
    #[must_use]
    pub fn into_bytes(self) -> TrackedVec<u8> {
        self.inner.into_bytes()
    }
}

impl Deref for TrackedString {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for TrackedString {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<[u8]> for TrackedString {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl Borrow<str> for TrackedString {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for TrackedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for TrackedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}

impl PartialEq for TrackedString {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for TrackedString {}

impl PartialEq<str> for TrackedString {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for TrackedString {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for TrackedString {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialOrd for TrackedString {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TrackedString {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for TrackedString {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Write for TrackedString {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.try_push_str(s).map_err(|_| fmt::Error)
    }
}

// ---------------------------------------------------------------------------
// Deterministic TrackedHashMap<K, V> & TrackedHashSet<K>
// ---------------------------------------------------------------------------

const CTRL_EMPTY: u8 = 0x00;
const CTRL_TOMBSTONE: u8 = 0x01;
const CTRL_OCCUPIED_BIT: u8 = 0x80;
const MIN_TABLE_CAP: usize = 8;

#[inline]
const fn h2_tag(hash: u64) -> u8 {
    CTRL_OCCUPIED_BIT | ((hash >> 57) as u8)
}

#[inline]
const fn max_load_for_cap(cap: usize) -> usize {
    // Overflow-free `floor(cap * 7 / 10)` keeps average probe lengths <= ~1.2 slots.
    (cap / 10) * 7 + ((cap % 10) * 7) / 10
}

#[inline]
fn capacity_for_entries(entries: usize) -> Option<usize> {
    if entries == 0 {
        return Some(0);
    }
    let min_buckets = entries.checked_mul(10)?.div_ceil(7).max(MIN_TABLE_CAP);
    min_buckets.checked_next_power_of_two()
}

/// Deterministic open-addressing hash map backed by [`TrackedVec`] (`ADR-0113`, `ADR-0011`).
///
/// Uses fixed-seed [`crate::hash::FxHasher`] (zero OS entropy, identical iteration order across
/// runs), stores a 1-byte H2 control tag per slot for fast probing, accounts 100% of both control
/// and slot buffers through the underlying [`MemoryManager`] or [`SharedResources`], and leaves
/// the map completely untouched with zero leaked bytes if a growth allocation fails.
pub struct TrackedHashMap<K, V> {
    ctrl: TrackedVec<u8>,
    slots: TrackedVec<Option<(K, V)>>,
    len: usize,
    tombstones: usize,
}

impl<K, V> TrackedHashMap<K, V> {
    /// Creates an empty map bounded by `manager` / `class`. Does not allocate until growth.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            ctrl: TrackedVec::new(Arc::clone(&manager), class),
            slots: TrackedVec::new(manager, class),
            len: 0,
            tombstones: 0,
        }
    }

    /// Creates an empty map bounded by a statement's [`SharedResources`].
    #[must_use]
    pub fn new_query(res: SharedResources) -> Self {
        Self {
            ctrl: TrackedVec::new_query(res.clone()),
            slots: TrackedVec::new_query(res),
            len: 0,
            tombstones: 0,
        }
    }

    /// Creates an empty unbounded deterministic map.
    #[must_use]
    pub fn new_unbounded() -> Self {
        Self::new_query(SharedResources::default())
    }

    /// Creates a map pre-allocated to hold at least `capacity` entries without rehashing.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::MemoryBudgetExceeded`] when budget is insufficient.
    pub fn try_with_capacity(
        capacity: usize,
        manager: Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<Self>
    where
        K: Hash + Eq,
    {
        let mut map = Self::new(manager, class);
        map.try_reserve(capacity)?;
        Ok(map)
    }

    /// Creates a query-bounded map pre-allocated to hold at least `capacity` entries.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_with_capacity_query(capacity: usize, res: SharedResources) -> Result<Self>
    where
        K: Hash + Eq,
    {
        let mut map = Self::new_query(res);
        map.try_reserve(capacity)?;
        Ok(map)
    }

    /// Number of live entries.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the map has zero live entries.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Maximum entries the current table can hold before rehashing.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        max_load_for_cap(self.ctrl.len())
    }

    /// Exact heap bytes accounted by both backing vectors (`ctrl` + `slots`).
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.ctrl
            .allocated_bytes()
            .saturating_add(self.slots.allocated_bytes())
    }

    /// Clears all entries without releasing the backing allocation.
    pub fn clear(&mut self) {
        self.ctrl.as_mut_slice().fill(CTRL_EMPTY);
        for slot in self.slots.as_mut_slice() {
            *slot = None;
        }
        self.len = 0;
        self.tombstones = 0;
    }

    /// Clears all entries and immediately releases both backing allocations back to the ledger.
    pub fn clear_and_release(&mut self) {
        self.ctrl.clear_and_release();
        self.slots.clear_and_release();
        self.len = 0;
        self.tombstones = 0;
    }

    /// Retains only entries satisfying `predicate`.
    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&K, &mut V) -> bool,
    {
        let ctrl = self.ctrl.as_mut_slice();
        let slots = self.slots.as_mut_slice();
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

    /// Deterministic iterator over `(&K, &V)` pairs in bucket order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.slots
            .as_slice()
            .iter()
            .filter_map(|slot| slot.as_ref().map(|(k, v)| (k, v)))
    }

    /// Deterministic iterator over `(&K, &mut V)` pairs in bucket order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.slots
            .as_mut_slice()
            .iter_mut()
            .filter_map(|slot| slot.as_mut().map(|(k, v)| (&*k, v)))
    }

    /// Deterministic iterator over keys.
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    /// Deterministic iterator over values.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    /// Deterministic iterator over mutable values.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.iter_mut().map(|(_, v)| v)
    }

    /// Drains all entries in deterministic bucket order while retaining backing capacity.
    ///
    /// Dropping the returned iterator early still clears all remaining entries so the map stays
    /// empty and consistent.
    pub fn drain(&mut self) -> TrackedHashMapDrain<'_, K, V> {
        let remaining = self.len;
        self.ctrl.as_mut_slice().fill(CTRL_EMPTY);
        self.len = 0;
        self.tombstones = 0;
        TrackedHashMapDrain {
            slots: self.slots.as_mut_slice(),
            idx: 0,
            remaining,
        }
    }
}

/// Drop-safe draining iterator over a [`TrackedHashMap`].
pub struct TrackedHashMapDrain<'a, K, V> {
    slots: &'a mut [Option<(K, V)>],
    idx: usize,
    remaining: usize,
}

impl<K, V> Iterator for TrackedHashMapDrain<'_, K, V> {
    type Item = (K, V);

    fn next(&mut self) -> Option<(K, V)> {
        if self.remaining == 0 {
            return None;
        }
        while self.idx < self.slots.len() {
            let cur = self.idx;
            self.idx += 1;
            if let Some(pair) = self.slots[cur].take() {
                self.remaining -= 1;
                return Some(pair);
            }
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for TrackedHashMapDrain<'_, K, V> {}

impl<K, V> Drop for TrackedHashMapDrain<'_, K, V> {
    fn drop(&mut self) {
        if self.remaining == 0 {
            return;
        }
        for slot in &mut self.slots[self.idx..] {
            let _ = slot.take();
        }
    }
}

impl<K: Hash + Eq, V> TrackedHashMap<K, V> {
    fn find_slot<Q>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let cap = self.ctrl.len();
        if cap == 0 || self.len == 0 {
            return None;
        }
        let hash = fx_hash_one(key);
        let tag = h2_tag(hash);
        let mask = cap - 1;
        let ctrl = self.ctrl.as_slice();
        let slots = self.slots.as_slice();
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

    /// Computes the target power-of-two bucket count for inserting `additional` more entries:
    /// - `Ok(None)`: current table already has room (including `cap == 0 && additional == 0`).
    /// - `Ok(Some(new_cap))`: rehash to `new_cap >= MIN_TABLE_CAP`.
    /// - `Err(MemoryBudgetExceeded)`: `self.len + additional` overflows addressable capacity.
    fn target_rehash_cap(&self, additional: usize) -> Result<Option<usize>> {
        let cap = self.ctrl.len();
        if additional == 0 && cap == 0 {
            return Ok(None);
        }
        let needed_live =
            self.len
                .checked_add(additional)
                .ok_or(crate::Error::MemoryBudgetExceeded {
                    used: usize::MAX,
                    budget: 0,
                })?;
        let needed_used = needed_live.saturating_add(self.tombstones);
        if cap > 0 && needed_used <= max_load_for_cap(cap) {
            return Ok(None);
        }
        let mut new_cap =
            capacity_for_entries(needed_live).ok_or(crate::Error::MemoryBudgetExceeded {
                used: needed_live,
                budget: 0,
            })?;
        if cap > 0 && needed_live > cap / 2 {
            let doubled = cap
                .checked_mul(2)
                .ok_or(crate::Error::MemoryBudgetExceeded {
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

    fn rehash(&mut self, new_cap: usize) -> Result<()> {
        debug_assert!(new_cap.is_power_of_two() && new_cap >= MIN_TABLE_CAP);
        let mut new_ctrl = self.ctrl.new_empty_like();
        new_ctrl.try_reserve_exact(new_cap)?;
        new_ctrl.try_resize(new_cap, CTRL_EMPTY)?;

        let mut new_slots = self.slots.new_empty_like();
        new_slots.try_reserve_exact(new_cap)?;
        new_slots.try_resize_with(new_cap, || None)?;

        self.install_rehashed(new_ctrl, new_slots);
        Ok(())
    }

    fn try_rehash_or_full(&mut self, new_cap: usize) -> Result<bool> {
        debug_assert!(new_cap.is_power_of_two() && new_cap >= MIN_TABLE_CAP);
        let mut new_ctrl = self.ctrl.new_empty_like();
        if !new_ctrl.try_reserve_or_full(new_cap)? {
            return Ok(false);
        }
        new_ctrl.try_resize(new_cap, CTRL_EMPTY)?;

        let mut new_slots = self.slots.new_empty_like();
        if !new_slots.try_reserve_or_full(new_cap)? {
            return Ok(false);
        }
        new_slots.try_resize_with(new_cap, || None)?;

        self.install_rehashed(new_ctrl, new_slots);
        Ok(true)
    }

    /// Infallibly moves all live entries from `self` into pre-allocated `new_ctrl` + `new_slots`.
    fn install_rehashed(
        &mut self,
        mut new_ctrl: TrackedVec<u8>,
        mut new_slots: TrackedVec<Option<(K, V)>>,
    ) {
        let mask = new_ctrl.len() - 1;
        let ctrl_slice = new_ctrl.as_mut_slice();
        let slots_slice = new_slots.as_mut_slice();
        for slot in self.slots.as_mut_slice() {
            let Some((k, v)) = slot.take() else {
                continue;
            };
            let hash = fx_hash_one(&k);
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

    /// Ensures capacity for at least `additional` more entries without rehashing.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_reserve(&mut self, additional: usize) -> Result<()> {
        if let Some(new_cap) = self.target_rehash_cap(additional)? {
            self.rehash(new_cap)?;
        }
        Ok(())
    }

    /// Ensures capacity for `additional` more entries if budget permits; returns `Ok(false)`
    /// (leaving `self` untouched) when budget is full.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] when cancelled.
    pub fn try_reserve_or_full(&mut self, additional: usize) -> Result<bool> {
        let new_cap = match self.target_rehash_cap(additional) {
            Ok(Some(c)) => c,
            Ok(None) => return Ok(true),
            Err(crate::Error::MemoryBudgetExceeded { .. }) => return Ok(false),
            Err(e) => return Err(e),
        };
        self.try_rehash_or_full(new_cap)
    }

    fn insert_within_capacity(&mut self, key: K, value: V) -> Option<V> {
        let cap = self.ctrl.len();
        debug_assert!(cap > 0);
        let hash = fx_hash_one(&key);
        let tag = h2_tag(hash);
        let mask = cap - 1;
        let ctrl = self.ctrl.as_mut_slice();
        let slots = self.slots.as_mut_slice();
        let mut idx = (hash as usize) & mask;
        let mut first_tombstone: Option<usize> = None;

        for _ in 0..cap {
            let c = ctrl[idx];
            if c == CTRL_EMPTY {
                let dst = first_tombstone.unwrap_or(idx);
                if first_tombstone.is_some() {
                    self.tombstones -= 1;
                }
                ctrl[dst] = tag;
                slots[dst] = Some((key, value));
                self.len += 1;
                return None;
            }
            if c == CTRL_TOMBSTONE {
                if first_tombstone.is_none() {
                    first_tombstone = Some(idx);
                }
            } else if c == tag
                && let Some((existing_k, existing_v)) = slots[idx].as_mut()
                && *existing_k == key
            {
                return Some(core::mem::replace(existing_v, value));
            }
            idx = (idx + 1) & mask;
        }
        // Guaranteed unreachable when `target_rehash_cap(1)` was satisfied before calling,
        // unless every non-matching slot was a tombstone.
        if let Some(dst) = first_tombstone {
            self.tombstones -= 1;
            ctrl[dst] = tag;
            slots[dst] = Some((key, value));
            self.len += 1;
        }
        None
    }

    /// Inserts `(key, value)` fallibly, returning the previous value if `key` was present.
    ///
    /// If `key` is already present, updates in place without growing. If growth fails, the map
    /// remains completely unchanged and zero bytes are leaked.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_insert(&mut self, key: K, value: V) -> Result<Option<V>> {
        if let Some(idx) = self.find_slot(&key)
            && let Some((_, existing)) = self.slots.as_mut_slice()[idx].as_mut()
        {
            return Ok(Some(core::mem::replace(existing, value)));
        }
        self.try_reserve(1)?;
        Ok(self.insert_within_capacity(key, value))
    }

    /// Inserts `(key, value)` if budget permits: returns `Ok(true)` if inserted/updated, or
    /// `Ok(false)` (leaving `self` unchanged) if budget is full.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] when cancelled.
    pub fn try_insert_or_full(&mut self, key: K, value: V) -> Result<bool> {
        if let Some(idx) = self.find_slot(&key)
            && let Some((_, existing)) = self.slots.as_mut_slice()[idx].as_mut()
        {
            *existing = value;
            return Ok(true);
        }
        if !self.try_reserve_or_full(1)? {
            return Ok(false);
        }
        let _ = self.insert_within_capacity(key, value);
        Ok(true)
    }

    /// Looks up `key` or inserts `make_value()` fallibly, returning a mutable reference to the
    /// stored value.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_get_or_insert_with<F>(&mut self, key: K, make_value: F) -> Result<&mut V>
    where
        F: FnOnce() -> V,
    {
        let dst = if let Some(idx) = self.find_slot(&key) {
            idx
        } else {
            self.try_reserve(1)?;
            // Evaluate `make_value` before mutating table metadata so a panic leaves the map intact.
            let value = make_value();
            let cap = self.ctrl.len();
            let hash = fx_hash_one(&key);
            let tag = h2_tag(hash);
            let mask = cap - 1;
            let ctrl = self.ctrl.as_mut_slice();
            let slots = self.slots.as_mut_slice();
            let mut idx = (hash as usize) & mask;
            let mut first_tombstone: Option<usize> = None;
            let mut chosen = None;
            for _ in 0..cap {
                let c = ctrl[idx];
                if c == CTRL_EMPTY {
                    chosen = Some((first_tombstone.unwrap_or(idx), first_tombstone.is_some()));
                    break;
                }
                if c == CTRL_TOMBSTONE && first_tombstone.is_none() {
                    first_tombstone = Some(idx);
                }
                idx = (idx + 1) & mask;
            }
            let (dst, reused_tombstone) =
                chosen.unwrap_or_else(|| (first_tombstone.expect("capacity reserved"), true));
            if reused_tombstone {
                self.tombstones -= 1;
            }
            ctrl[dst] = tag;
            slots[dst] = Some((key, value));
            self.len += 1;
            dst
        };
        Ok(&mut self.slots.as_mut_slice()[dst]
            .as_mut()
            .expect("entry present")
            .1)
    }

    /// Returns a reference to the value corresponding to `key`.
    #[inline]
    #[must_use]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.slots.as_slice()[idx].as_ref().map(|(_, v)| v)
    }

    /// Returns a mutable reference to the value corresponding to `key`.
    #[inline]
    #[must_use]
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.slots.as_mut_slice()[idx].as_mut().map(|(_, v)| v)
    }

    /// Returns the stored `(key, value)` pair for `key`.
    #[inline]
    #[must_use]
    pub fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.slots.as_slice()[idx].as_ref().map(|(k, v)| (k, v))
    }

    /// Returns whether `key` is present in the map.
    #[inline]
    #[must_use]
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.find_slot(key).is_some()
    }

    /// Removes `key` from the map and returns its value, if present.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.remove_entry(key).map(|(_, v)| v)
    }

    /// Removes `key` from the map and returns `(key, value)`, if present.
    pub fn remove_entry<Q>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.ctrl.as_mut_slice()[idx] = CTRL_TOMBSTONE;
        self.len -= 1;
        self.tombstones += 1;
        self.slots.as_mut_slice()[idx].take()
    }

    /// Fallibly clones the map under the same budget ledger.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_clone(&self) -> Result<Self>
    where
        K: Clone,
        V: Clone,
    {
        let ctrl = self.ctrl.try_clone()?;
        let slots = self.slots.try_clone()?;
        Ok(Self {
            ctrl,
            slots,
            len: self.len,
            tombstones: self.tombstones,
        })
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for TrackedHashMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Hash + Eq, V: PartialEq> PartialEq for TrackedHashMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}

impl<K: Hash + Eq, V: Eq> Eq for TrackedHashMap<K, V> {}

/// Owned deterministic iterator over a [`TrackedHashMap`].
pub struct TrackedHashMapIntoIter<K, V> {
    slots: TrackedVec<Option<(K, V)>>,
    idx: usize,
    remaining: usize,
}

impl<K, V> Iterator for TrackedHashMapIntoIter<K, V> {
    type Item = (K, V);

    fn next(&mut self) -> Option<(K, V)> {
        if self.remaining == 0 {
            return None;
        }
        let slice = self.slots.as_mut_slice();
        while self.idx < slice.len() {
            let cur = self.idx;
            self.idx += 1;
            if let Some(pair) = slice[cur].take() {
                self.remaining -= 1;
                return Some(pair);
            }
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for TrackedHashMapIntoIter<K, V> {}

impl<K, V> IntoIterator for TrackedHashMap<K, V> {
    type Item = (K, V);
    type IntoIter = TrackedHashMapIntoIter<K, V>;

    fn into_iter(self) -> Self::IntoIter {
        TrackedHashMapIntoIter {
            slots: self.slots,
            idx: 0,
            remaining: self.len,
        }
    }
}

/// Borrowing deterministic iterator over a [`TrackedHashMap`].
pub struct TrackedHashMapIter<'a, K, V> {
    inner: core::slice::Iter<'a, Option<(K, V)>>,
    remaining: usize,
}

impl<'a, K, V> Iterator for TrackedHashMapIter<'a, K, V> {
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

impl<K, V> ExactSizeIterator for TrackedHashMapIter<'_, K, V> {}

impl<'a, K, V> IntoIterator for &'a TrackedHashMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = TrackedHashMapIter<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        TrackedHashMapIter {
            inner: self.slots.as_slice().iter(),
            remaining: self.len,
        }
    }
}

/// Mutable borrowing deterministic iterator over a [`TrackedHashMap`].
pub struct TrackedHashMapIterMut<'a, K, V> {
    inner: core::slice::IterMut<'a, Option<(K, V)>>,
    remaining: usize,
}

impl<'a, K, V> Iterator for TrackedHashMapIterMut<'a, K, V> {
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

impl<K, V> ExactSizeIterator for TrackedHashMapIterMut<'_, K, V> {}

impl<'a, K, V> IntoIterator for &'a mut TrackedHashMap<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = TrackedHashMapIterMut<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        TrackedHashMapIterMut {
            inner: self.slots.as_mut_slice().iter_mut(),
            remaining: self.len,
        }
    }
}

/// Deterministic open-addressing hash set backed by [`TrackedHashMap`] (`ADR-0113`, `ADR-0011`).
pub struct TrackedHashSet<K> {
    map: TrackedHashMap<K, ()>,
}

impl<K> TrackedHashSet<K> {
    /// Creates an empty set bounded by `manager` / `class`.
    #[must_use]
    pub fn new(manager: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            map: TrackedHashMap::new(manager, class),
        }
    }

    /// Creates an empty set bounded by a statement's [`SharedResources`].
    #[must_use]
    pub fn new_query(res: SharedResources) -> Self {
        Self {
            map: TrackedHashMap::new_query(res),
        }
    }

    /// Creates an empty unbounded deterministic set.
    #[must_use]
    pub fn new_unbounded() -> Self {
        Self {
            map: TrackedHashMap::new_unbounded(),
        }
    }

    /// Creates a set pre-allocated for at least `capacity` elements.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::MemoryBudgetExceeded`] when budget is insufficient.
    pub fn try_with_capacity(
        capacity: usize,
        manager: Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<Self>
    where
        K: Hash + Eq,
    {
        Ok(Self {
            map: TrackedHashMap::try_with_capacity(capacity, manager, class)?,
        })
    }

    /// Creates a query-bounded set pre-allocated for at least `capacity` elements.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_with_capacity_query(capacity: usize, res: SharedResources) -> Result<Self>
    where
        K: Hash + Eq,
    {
        Ok(Self {
            map: TrackedHashMap::try_with_capacity_query(capacity, res)?,
        })
    }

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

    /// Exact heap bytes accounted by the backing table.
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.map.allocated_bytes()
    }

    /// Clears all elements without releasing backing capacity.
    #[inline]
    pub fn clear(&mut self) {
        self.map.clear();
    }

    /// Clears all elements and immediately releases the backing allocation.
    #[inline]
    pub fn clear_and_release(&mut self) {
        self.map.clear_and_release();
    }

    /// Retains only elements satisfying `predicate`.
    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&K) -> bool,
    {
        self.map.retain(|k, ()| predicate(k));
    }

    /// Deterministic iterator over elements in bucket order.
    pub fn iter(&self) -> impl Iterator<Item = &K> {
        self.map.keys()
    }
}

impl<K: Hash + Eq> TrackedHashSet<K> {
    /// Reserves capacity for at least `additional` more elements.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_reserve(&mut self, additional: usize) -> Result<()> {
        self.map.try_reserve(additional)
    }

    /// Reserves capacity for `additional` more elements if budget permits; returns `Ok(false)` if
    /// full.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] when cancelled.
    #[inline]
    pub fn try_reserve_or_full(&mut self, additional: usize) -> Result<bool> {
        self.map.try_reserve_or_full(additional)
    }

    /// Inserts `value` fallibly; returns `Ok(true)` if newly inserted, `Ok(false)` if already
    /// present.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    #[inline]
    pub fn try_insert(&mut self, value: K) -> Result<bool> {
        Ok(self.map.try_insert(value, ())?.is_none())
    }

    /// Inserts `value` if budget permits; returns `Ok(true)` if inserted or already present, or
    /// `Ok(false)` (unchanged) if budget is full.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] when cancelled.
    #[inline]
    pub fn try_insert_or_full(&mut self, value: K) -> Result<bool> {
        self.map.try_insert_or_full(value, ())
    }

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

    /// Fallibly clones the set under the same budget ledger.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_clone(&self) -> Result<Self>
    where
        K: Clone,
    {
        Ok(Self {
            map: self.map.try_clone()?,
        })
    }
}

impl<K: fmt::Debug> fmt::Debug for TrackedHashSet<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl<K: Hash + Eq> PartialEq for TrackedHashSet<K> {
    fn eq(&self, other: &Self) -> bool {
        self.map == other.map
    }
}

impl<K: Hash + Eq> Eq for TrackedHashSet<K> {}

/// Owned deterministic iterator over a [`TrackedHashSet`].
pub struct TrackedHashSetIntoIter<K>(TrackedHashMapIntoIter<K, ()>);

impl<K> Iterator for TrackedHashSetIntoIter<K> {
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

impl<K> ExactSizeIterator for TrackedHashSetIntoIter<K> {}

impl<K> IntoIterator for TrackedHashSet<K> {
    type Item = K;
    type IntoIter = TrackedHashSetIntoIter<K>;

    fn into_iter(self) -> Self::IntoIter {
        TrackedHashSetIntoIter(self.map.into_iter())
    }
}

// ---------------------------------------------------------------------------
// TrackedArc<T> (shared payload with exact Arc heap accounting)
// ---------------------------------------------------------------------------

enum TrackedArcCharge {
    Manager(MemoryGuard),
    Query { res: SharedResources, bytes: usize },
}

impl TrackedArcCharge {
    #[inline]
    fn bytes(&self) -> usize {
        match self {
            Self::Manager(guard) => guard.bytes() as usize,
            Self::Query { bytes, .. } => *bytes,
        }
    }
}

impl Drop for TrackedArcCharge {
    fn drop(&mut self) {
        if let Self::Query { res, bytes } = self
            && *bytes > 0
            && res.is_some()
        {
            res.get().release(*bytes);
        }
    }
}

struct TrackedArcInner<T> {
    value: T,
    charge: TrackedArcCharge,
}

/// Computes the exact heap allocation size of `Arc<U>` (`#[repr(C)] { strong, weak, data: U }`).
const fn exact_arc_layout_size<U>() -> usize {
    let header = core::mem::size_of::<usize>() * 2;
    let align_u = core::mem::align_of::<U>();
    let align_usize = core::mem::align_of::<usize>();
    let align = if align_u > align_usize {
        align_u
    } else {
        align_usize
    };
    let offset = (header + align - 1) & !(align - 1);
    let total = offset + core::mem::size_of::<U>();
    (total + align - 1) & !(align - 1)
}

/// Reference-counted shared value whose exact `Arc` heap allocation (plus optional extra inline
/// heap payload) is reserved against a [`MemoryManager`] class or [`SharedResources`] before
/// allocation and released automatically when the last handle drops (`ADR-0113`).
pub struct TrackedArc<T> {
    inner: Arc<TrackedArcInner<T>>,
}

impl<T> TrackedArc<T> {
    /// Exact heap bytes allocated by the `Arc` control block + `T` + accounting handle.
    #[inline]
    #[must_use]
    pub const fn base_allocation_bytes() -> usize {
        exact_arc_layout_size::<TrackedArcInner<T>>()
    }

    /// Allocates a [`TrackedArc`] charged to `manager` / `class`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::MemoryBudgetExceeded`] if reserving the `Arc` allocation fails,
    /// without allocating on the heap.
    pub fn try_new(value: T, manager: Arc<MemoryManager>, class: MemoryClass) -> Result<Self> {
        Self::try_new_with_extra(value, 0, manager, class)
    }

    /// Allocates a [`TrackedArc`] charging the exact `Arc` allocation plus `extra_bytes` of
    /// externally owned payload memory to `manager` / `class`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::MemoryBudgetExceeded`] if budget is insufficient.
    pub fn try_new_with_extra(
        value: T,
        extra_bytes: usize,
        manager: Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<Self> {
        let bytes = Self::base_allocation_bytes().saturating_add(extra_bytes);
        let guard = manager
            .try_reserve(class, bytes as u64)
            .ok_or_else(|| manager.budget_exceeded_error(class, bytes as u64))?;
        let charge = TrackedArcCharge::Manager(guard);
        Ok(Self {
            inner: Arc::new(TrackedArcInner { value, charge }),
        })
    }

    /// Allocates a query-bounded [`TrackedArc`] charged to `res`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_new_query(value: T, res: SharedResources) -> Result<Self> {
        Self::try_new_query_with_extra(value, 0, res)
    }

    /// Allocates a query-bounded [`TrackedArc`] charging the exact `Arc` allocation plus
    /// `extra_bytes` to `res`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::QueryCancelled`] or [`crate::Error::MemoryBudgetExceeded`].
    pub fn try_new_query_with_extra(
        value: T,
        extra_bytes: usize,
        res: SharedResources,
    ) -> Result<Self> {
        res.check_cancel()?;
        let bytes = Self::base_allocation_bytes().saturating_add(extra_bytes);
        if res.is_some() {
            res.get().reserve(bytes)?;
        }
        let charge = TrackedArcCharge::Query { res, bytes };
        Ok(Self {
            inner: Arc::new(TrackedArcInner { value, charge }),
        })
    }

    /// Total bytes currently accounted by this shared allocation (`base_allocation_bytes + extra`).
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.inner.charge.bytes()
    }

    /// Number of strong handles pointing to the same allocation.
    #[inline]
    #[must_use]
    pub fn strong_count(this: &Self) -> usize {
        Arc::strong_count(&this.inner)
    }

    /// Whether two handles point to the exact same allocation.
    #[inline]
    #[must_use]
    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        Arc::ptr_eq(&this.inner, &other.inner)
    }

    /// Unwraps the inner value if this is the sole strong handle, releasing its reservation.
    ///
    /// # Errors
    ///
    /// Returns `Err(this)` when more than one strong handle exists.
    pub fn try_unwrap(this: Self) -> core::result::Result<T, Self> {
        match Arc::try_unwrap(this.inner) {
            Ok(inner) => {
                let TrackedArcInner { value, charge } = inner;
                drop(charge);
                Ok(value)
            }
            Err(inner) => Err(Self { inner }),
        }
    }
}

impl<T> Clone for TrackedArc<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Deref for TrackedArc<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.inner.value
    }
}

impl<T> AsRef<T> for TrackedArc<T> {
    #[inline]
    fn as_ref(&self) -> &T {
        &self.inner.value
    }
}

impl<T> Borrow<T> for TrackedArc<T> {
    #[inline]
    fn borrow(&self) -> &T {
        &self.inner.value
    }
}

impl<T: fmt::Debug> fmt::Debug for TrackedArc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.inner.value, f)
    }
}

impl<T: fmt::Display> fmt::Display for TrackedArc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.inner.value, f)
    }
}

impl<T: PartialEq> PartialEq for TrackedArc<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.inner.value == other.inner.value
    }
}

impl<T: Eq> Eq for TrackedArc<T> {}

impl<T: PartialOrd> PartialOrd for TrackedArc<T> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.inner.value.partial_cmp(&other.inner.value)
    }
}

impl<T: Ord> Ord for TrackedArc<T> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.inner.value.cmp(&other.inner.value)
    }
}

impl<T: Hash> Hash for TrackedArc<T> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.inner.value.hash(state);
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::fmt::Write as _;

    use crate::{Error, MemoryClass, MemoryManager, MemoryShares};

    use super::{TrackedArc, TrackedHashMap, TrackedHashSet, TrackedString};

    #[test]
    fn tracked_string_grows_clones_truncates_and_rejects_oom_cleanly() {
        let mem = MemoryManager::with_shares(4096, MemoryShares::unlimited().with_query(64));
        let mut s = TrackedString::new(Arc::clone(&mem), MemoryClass::Query);
        assert!(s.is_empty());
        assert_eq!(mem.used(MemoryClass::Query), 0);

        s.try_push_str("hello").expect("fits");
        s.try_push(' ').expect("fits");
        write!(&mut s, "world {}", 42).expect("fits");
        assert_eq!(s.as_str(), "hello world 42");
        assert_eq!(mem.used(MemoryClass::Query) as usize, s.allocated_bytes());

        // Oversized append fails cleanly without mutating existing string or leaking bytes.
        let before_bytes = mem.used(MemoryClass::Query);
        let big = "x".repeat(128);
        assert!(matches!(
            s.try_push_str(&big),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(s.as_str(), "hello world 42");
        assert_eq!(mem.used(MemoryClass::Query), before_bytes);

        // Pop + UTF-8 truncate + release.
        assert_eq!(s.pop(), Some('2'));
        s.truncate(5);
        assert_eq!(s.as_str(), "hello");
        s.clear_and_release();
        assert_eq!(mem.used(MemoryClass::Query), 0);
    }

    #[test]
    fn tracked_hashmap_is_deterministic_handles_tombstones_and_rolls_back_oom() {
        let mem =
            MemoryManager::with_shares(1 << 20, MemoryShares::unlimited().with_query(64 * 1024));
        let mut m1 = TrackedHashMap::new(Arc::clone(&mem), MemoryClass::Query);
        let mut m2 = TrackedHashMap::new(Arc::clone(&mem), MemoryClass::Query);
        for i in 0..200u64 {
            assert_eq!(m1.try_insert(format!("k{i:03}"), i).expect("fit"), None);
            assert_eq!(m2.try_insert(format!("k{i:03}"), i).expect("fit"), None);
        }
        // Deterministic bucket order across independent instances.
        let o1: Vec<(String, u64)> = m1.iter().map(|(k, &v)| (k.clone(), v)).collect();
        let o2: Vec<(String, u64)> = m2.iter().map(|(k, &v)| (k.clone(), v)).collect();
        assert_eq!(o1, o2);

        // Delete 150 entries and re-insert to exercise tombstone reuse + in-place rehash.
        for i in 0..150u64 {
            assert_eq!(m1.remove(&format!("k{i:03}")), Some(i));
        }
        assert_eq!(m1.len(), 50);
        for i in 1000..1150u64 {
            assert_eq!(m1.try_insert(format!("k{i:04}"), i).expect("fit"), None);
        }
        assert_eq!(m1.len(), 200);
        for i in 150..200u64 {
            assert_eq!(m1.get(&format!("k{i:03}")), Some(&i));
        }
        for i in 1000..1150u64 {
            assert_eq!(m1.get(&format!("k{i:04}")), Some(&i));
        }
        drop(m1);
        drop(m2);
        assert_eq!(mem.used(MemoryClass::Query), 0);

        // Tight budget OOM rollback: existing entries stay intact and zero bytes leak.
        let tight = MemoryManager::with_shares(1 << 20, MemoryShares::unlimited().with_query(320));
        let mut m = TrackedHashMap::<u64, u64>::new(Arc::clone(&tight), MemoryClass::Query);
        let mut inserted = 0u64;
        for i in 0..100u64 {
            match m.try_insert(i, i * 10) {
                Ok(_) => inserted += 1,
                Err(Error::MemoryBudgetExceeded { .. }) => break,
                Err(other) => panic!("unexpected error: {other}"),
            }
        }
        assert!(inserted > 0 && inserted < 100);
        assert_eq!(m.len() as u64, inserted);
        assert_eq!(tight.used(MemoryClass::Query) as usize, m.allocated_bytes());
        for i in 0..inserted {
            assert_eq!(m.get(&i), Some(&(i * 10)));
        }
        // In-place update of existing key still succeeds at full budget.
        assert_eq!(m.try_insert(0, 999).expect("in-place update"), Some(0));
        assert_eq!(m.get(&0), Some(&999));
        drop(m);
        assert_eq!(tight.used(MemoryClass::Query), 0);
    }

    #[test]
    fn tracked_hashset_and_tracked_arc_release_all_bytes_on_drop() {
        let mem = MemoryManager::with_shares(1 << 20, MemoryShares::unlimited().with_query(4096));
        let mut set = TrackedHashSet::new(Arc::clone(&mem), MemoryClass::Query);
        for i in 0..32u64 {
            assert!(set.try_insert(i).expect("fit"));
        }
        assert!(!set.try_insert(5).expect("duplicate"));
        assert!(set.contains(&5));
        assert!(set.remove(&5));
        assert!(!set.contains(&5));
        assert_eq!(mem.used(MemoryClass::Query) as usize, set.allocated_bytes());
        drop(set);
        assert_eq!(mem.used(MemoryClass::Query), 0);

        // TrackedArc exact accounting + clone/drop + tight-budget refusal.
        let a =
            TrackedArc::try_new_with_extra([7u64; 4], 128, Arc::clone(&mem), MemoryClass::Query)
                .expect("fit");
        let expected = TrackedArc::<[u64; 4]>::base_allocation_bytes() + 128;
        assert_eq!(a.allocated_bytes(), expected);
        assert_eq!(mem.used(MemoryClass::Query) as usize, expected);
        let b = Arc::clone(&Arc::new(a.clone()));
        assert_eq!(TrackedArc::strong_count(&a), 2);
        drop(b);
        assert_eq!(TrackedArc::strong_count(&a), 1);
        assert_eq!(mem.used(MemoryClass::Query) as usize, expected);
        let unwrapped = TrackedArc::try_unwrap(a).expect("sole owner");
        assert_eq!(unwrapped, [7u64; 4]);
        assert_eq!(mem.used(MemoryClass::Query), 0);

        // Refusal when budget < allocation leaves used == 0.
        let tiny = MemoryManager::with_shares(1 << 20, MemoryShares::unlimited().with_query(8));
        assert!(matches!(
            TrackedArc::try_new(123u64, Arc::clone(&tiny), MemoryClass::Query),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(tiny.used(MemoryClass::Query), 0);
    }

    #[test]
    fn tracked_hashmap_edge_cases_zero_reserve_overflow_partial_drain_and_panic_safety() {
        let mem =
            MemoryManager::with_shares(1 << 20, MemoryShares::unlimited().with_query(64 * 1024));
        // 1. Empty map: try_with_capacity(0), try_reserve(0), try_reserve_or_full(0) must not panic.
        let mut empty =
            TrackedHashMap::<u64, u64>::try_with_capacity(0, Arc::clone(&mem), MemoryClass::Query)
                .expect("zero cap");
        empty.try_reserve(0).expect("zero reserve");
        assert!(empty.try_reserve_or_full(0).expect("zero reserve or full"));
        assert_eq!(empty.allocated_bytes(), 0);

        // 2. Overflowing additional count returns MemoryBudgetExceeded / Ok(false), never panics.
        assert!(matches!(
            empty.try_reserve(usize::MAX),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert!(!empty.try_reserve_or_full(usize::MAX).expect("or_full"));
        empty.try_insert(1, 10).expect("fit");
        assert!(matches!(
            empty.try_reserve(usize::MAX),
            Err(Error::MemoryBudgetExceeded { .. })
        ));

        // 3. Partial drain dropped early clears remaining slots so rehash never resurrects zombies.
        let mut m = TrackedHashMap::<u64, u64>::new(Arc::clone(&mem), MemoryClass::Query);
        for i in 0..32u64 {
            m.try_insert(i, i * 2).expect("fit");
        }
        {
            let mut d = m.drain();
            assert!(d.next().is_some());
            // Drop `d` with 31 entries still un-yielded.
        }
        assert!(m.is_empty());
        assert_eq!(m.iter().count(), 0);
        for i in 100..140u64 {
            assert_eq!(m.try_insert(i, i).expect("fit"), None);
        }
        assert_eq!(m.len(), 40);
        for i in 0..32u64 {
            assert_eq!(m.get(&i), None);
        }

        // 4. Panic inside `try_get_or_insert_with` leaves the map consistent.
        let mut pm = TrackedHashMap::<u64, u64>::new(Arc::clone(&mem), MemoryClass::Query);
        pm.try_insert(1, 10).expect("fit");
        pm.remove(&1);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = pm.try_get_or_insert_with(2, || panic!("boom"));
        }));
        assert!(panicked.is_err());
        assert_eq!(pm.len(), 0);
        for i in 0..64u64 {
            assert_eq!(pm.try_insert(i, i + 1).expect("fit"), None);
        }
        assert_eq!(pm.len(), 64);
    }
}
