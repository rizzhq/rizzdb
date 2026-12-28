//! In-memory deterministic hashing (`ADR-0011`): a fast, fixed-seed non-cryptographic hasher
//! ([`FxHasher`]) and `no_std`/`alloc`-compatible deterministic open-addressing tables
//! ([`FxMap`], [`FxSet`]) with zero OS entropy (`RandomState`-free).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::borrow::Borrow;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::Index;

/// A fast non-cryptographic hasher for group keys and other in-memory tables (FxHash-style
/// multiply-rotate).
#[derive(Clone, Copy, Default)]
pub struct FxHasher(u64);

impl Hasher for FxHasher {
    fn finish(&self) -> u64 {
        // The multiply leaves low bits depending on low input bits only; the table picks
        // buckets from low bits, so rotate the well-mixed high bits down (as rustc-hash 2).
        self.0.rotate_left(26)
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl FxHasher {
    /// The raw state, without the rotation [`Hasher::finish`] applies.
    #[inline]
    #[must_use]
    pub fn state(self) -> u64 {
        self.0
    }

    /// The hash for a table that takes a bucket from the low bits and a tag from the high
    /// ones (a hash-grouping table). A write's multiply leaves each bit depending on the input bits
    /// below it only, so keys that differ in high bits alone (texts by their last bytes)
    /// differ in few bits of the state; the two halves of a full product, folded, depend on
    /// every bit.
    #[inline]
    #[must_use]
    pub fn folded(self) -> u64 {
        let m = u128::from(self.0) * 0x9e37_79b9_7f4a_7c15_u128;
        // The product's two halves.
        #[allow(clippy::cast_possible_truncation)]
        let (low, high) = (m as u64, (m >> 64) as u64);
        low ^ high
    }
}

/// Computes a deterministic folded [`FxHasher`] digest for `key`.
#[inline]
#[must_use]
pub fn fx_hash_one<K: Hash + ?Sized>(key: &K) -> u64 {
    let mut h = FxHasher::default();
    key.hash(&mut h);
    h.folded()
}

// ---------------------------------------------------------------------------
// Deterministic FxMap<K, V> and FxSet<K> (zero RandomState, alloc-only)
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
    (cap / 10) * 7 + ((cap % 10) * 7) / 10
}

#[inline]
fn capacity_for_entries(entries: usize) -> usize {
    if entries == 0 {
        return 0;
    }
    let min_buckets = entries
        .checked_mul(10)
        .expect("FxMap capacity overflow")
        .div_ceil(7)
        .max(MIN_TABLE_CAP);
    min_buckets
        .checked_next_power_of_two()
        .expect("FxMap capacity overflow")
}

/// Deterministic open-addressing hash map backed by [`FxHasher`] (`ADR-0011`).
///
/// Replaces `std::collections::HashMap` in engine crates so hashing uses zero OS entropy
/// (`RandomState`), iteration order is identical across runs, and the collection compiles under
/// `no_std` + `alloc`. For fallible memory-budgeted tables, use [`crate::TrackedHashMap`].
#[derive(Clone)]
pub struct FxMap<K, V> {
    ctrl: Vec<u8>,
    slots: Vec<Option<(K, V)>>,
    len: usize,
    tombstones: usize,
}

impl<K, V> Default for FxMap<K, V> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> FxMap<K, V> {
    /// Creates an empty map without allocating.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ctrl: Vec::new(),
            slots: Vec::new(),
            len: 0,
            tombstones: 0,
        }
    }

    /// Creates an empty map pre-sized for at least `capacity` entries without rehashing.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        if capacity == 0 {
            return Self::new();
        }
        let buckets = capacity_for_entries(capacity);
        let mut slots = Vec::with_capacity(buckets);
        slots.resize_with(buckets, || None);
        Self {
            ctrl: vec![CTRL_EMPTY; buckets],
            slots,
            len: 0,
            tombstones: 0,
        }
    }

    /// Number of live entries.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the map is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Maximum entries held before rehashing.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        max_load_for_cap(self.ctrl.len())
    }

    /// Clears all entries without releasing backing capacity.
    pub fn clear(&mut self) {
        self.ctrl.fill(CTRL_EMPTY);
        for slot in &mut self.slots {
            *slot = None;
        }
        self.len = 0;
        self.tombstones = 0;
    }

    /// Retains only entries satisfying `predicate`.
    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&K, &mut V) -> bool,
    {
        for i in 0..self.ctrl.len() {
            if (self.ctrl[i] & CTRL_OCCUPIED_BIT) != 0
                && let Some((k, v)) = self.slots[i].as_mut()
                && !predicate(k, v)
            {
                self.slots[i] = None;
                self.ctrl[i] = CTRL_TOMBSTONE;
                self.len -= 1;
                self.tombstones += 1;
            }
        }
    }

    /// Deterministic iterator over `(&K, &V)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.slots
            .iter()
            .filter_map(|slot| slot.as_ref().map(|(k, v)| (k, v)))
    }

    /// Deterministic iterator over `(&K, &mut V)` pairs.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.slots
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

    /// Drains all entries in deterministic order while retaining backing capacity.
    ///
    /// Dropping the returned iterator early still clears all remaining entries so the map stays
    /// empty and consistent.
    pub fn drain(&mut self) -> FxMapDrain<'_, K, V> {
        let remaining = self.len;
        self.ctrl.fill(CTRL_EMPTY);
        self.len = 0;
        self.tombstones = 0;
        FxMapDrain {
            slots: &mut self.slots,
            idx: 0,
            remaining,
        }
    }
}

/// Drop-safe draining iterator over an [`FxMap`].
pub struct FxMapDrain<'a, K, V> {
    slots: &'a mut [Option<(K, V)>],
    idx: usize,
    remaining: usize,
}

impl<K, V> Iterator for FxMapDrain<'_, K, V> {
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

impl<K, V> ExactSizeIterator for FxMapDrain<'_, K, V> {}

impl<K, V> Drop for FxMapDrain<'_, K, V> {
    fn drop(&mut self) {
        if self.remaining == 0 {
            return;
        }
        for slot in &mut self.slots[self.idx..] {
            let _ = slot.take();
        }
    }
}

impl<K: Hash + Eq, V> FxMap<K, V> {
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
        let mut idx = (hash as usize) & mask;
        for _ in 0..cap {
            let c = self.ctrl[idx];
            if c == CTRL_EMPTY {
                return None;
            }
            if c == tag
                && let Some((k, _)) = self.slots[idx].as_ref()
                && k.borrow() == key
            {
                return Some(idx);
            }
            idx = (idx + 1) & mask;
        }
        None
    }

    fn rehash(&mut self, new_cap: usize) {
        debug_assert!(new_cap.is_power_of_two() && new_cap >= MIN_TABLE_CAP);
        let mut new_ctrl = vec![CTRL_EMPTY; new_cap];
        let mut new_slots = Vec::with_capacity(new_cap);
        new_slots.resize_with(new_cap, || None);
        let mask = new_cap - 1;
        for slot in &mut self.slots {
            let Some((k, v)) = slot.take() else {
                continue;
            };
            let hash = fx_hash_one(&k);
            let tag = h2_tag(hash);
            let mut idx = (hash as usize) & mask;
            while new_ctrl[idx] != CTRL_EMPTY {
                idx = (idx + 1) & mask;
            }
            new_ctrl[idx] = tag;
            new_slots[idx] = Some((k, v));
        }
        self.ctrl = new_ctrl;
        self.slots = new_slots;
        self.tombstones = 0;
    }

    /// Reserves capacity for at least `additional` more entries without rehashing.
    pub fn reserve(&mut self, additional: usize) {
        let cap = self.ctrl.len();
        if additional == 0 && cap == 0 {
            return;
        }
        let needed_live = self
            .len
            .checked_add(additional)
            .expect("FxMap capacity overflow");
        let needed_used = needed_live.saturating_add(self.tombstones);
        if cap > 0 && needed_used <= max_load_for_cap(cap) {
            return;
        }
        let mut new_cap = capacity_for_entries(needed_live);
        if cap > 0 && needed_live > cap / 2 {
            new_cap = new_cap.max(cap.checked_mul(2).expect("FxMap capacity overflow"));
        } else if cap > 0 {
            new_cap = new_cap.max(cap);
        }
        self.rehash(new_cap);
    }

    /// Shrinks backing capacity to fit the current number of entries.
    pub fn shrink_to_fit(&mut self) {
        self.shrink_to(0);
    }

    /// Shrinks backing capacity with a lower bound of `min_capacity`.
    pub fn shrink_to(&mut self, min_capacity: usize) {
        let needed = self.len.max(min_capacity);
        if needed == 0 {
            self.ctrl = Vec::new();
            self.slots = Vec::new();
            self.tombstones = 0;
            return;
        }
        let target = capacity_for_entries(needed);
        if target < self.ctrl.len() {
            self.rehash(target);
        }
    }

    /// Inserts `(key, value)`, returning the previous value if `key` was present.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if let Some(idx) = self.find_slot(&key)
            && let Some((_, existing)) = self.slots[idx].as_mut()
        {
            return Some(core::mem::replace(existing, value));
        }
        self.reserve(1);
        let (idx, tag, reused_tombstone) = self.find_insert_slot(&key);
        if reused_tombstone {
            self.tombstones -= 1;
        }
        self.ctrl[idx] = tag;
        self.slots[idx] = Some((key, value));
        self.len += 1;
        None
    }

    /// Finds an empty/tombstone slot for `key` (assumed absent and table has headroom).
    fn find_insert_slot(&self, key: &K) -> (usize, u8, bool) {
        let cap = self.ctrl.len();
        let hash = fx_hash_one(key);
        let tag = h2_tag(hash);
        let mask = cap - 1;
        let mut idx = (hash as usize) & mask;
        let mut first_tombstone: Option<usize> = None;
        for _ in 0..cap {
            let c = self.ctrl[idx];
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

    /// Returns an [`FxEntry`] for in-place lookup/insertion of `key`.
    pub fn entry(&mut self, key: K) -> FxEntry<'_, K, V> {
        if let Some(idx) = self.find_slot(&key) {
            FxEntry::Occupied(FxOccupiedEntry { map: self, idx })
        } else {
            FxEntry::Vacant(FxVacantEntry { map: self, key })
        }
    }

    /// Returns a reference to the value for `key`.
    #[inline]
    #[must_use]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.slots[idx].as_ref().map(|(_, v)| v)
    }

    /// Returns a mutable reference to the value for `key`.
    #[inline]
    #[must_use]
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.slots[idx].as_mut().map(|(_, v)| v)
    }

    /// Returns `(&K, &V)` for `key`.
    #[inline]
    #[must_use]
    pub fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.slots[idx].as_ref().map(|(k, v)| (k, v))
    }

    /// Whether `key` is present.
    #[inline]
    #[must_use]
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.find_slot(key).is_some()
    }

    /// Removes `key` and returns its value.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.remove_entry(key).map(|(_, v)| v)
    }

    /// Removes `key` and returns `(key, value)`.
    pub fn remove_entry<Q>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let idx = self.find_slot(key)?;
        self.ctrl[idx] = CTRL_TOMBSTONE;
        self.len -= 1;
        self.tombstones += 1;
        self.slots[idx].take()
    }
}

/// Entry API for [`FxMap`].
pub enum FxEntry<'a, K, V> {
    /// An occupied entry.
    Occupied(FxOccupiedEntry<'a, K, V>),
    /// A vacant entry.
    Vacant(FxVacantEntry<'a, K, V>),
}

/// View into an occupied entry in an [`FxMap`].
pub struct FxOccupiedEntry<'a, K, V> {
    map: &'a mut FxMap<K, V>,
    idx: usize,
}

impl<'a, K, V> FxOccupiedEntry<'a, K, V> {
    /// Reference to the entry's key.
    #[must_use]
    pub fn key(&self) -> &K {
        &self.map.slots[self.idx].as_ref().expect("occupied").0
    }

    /// Reference to the entry's value.
    #[must_use]
    pub fn get(&self) -> &V {
        &self.map.slots[self.idx].as_ref().expect("occupied").1
    }

    /// Mutable reference to the entry's value.
    #[must_use]
    pub fn get_mut(&mut self) -> &mut V {
        &mut self.map.slots[self.idx].as_mut().expect("occupied").1
    }

    /// Converts the entry into a mutable reference to its value.
    #[must_use]
    pub fn into_mut(self) -> &'a mut V {
        &mut self.map.slots[self.idx].as_mut().expect("occupied").1
    }

    /// Replaces the entry's value, returning the old value.
    pub fn insert(&mut self, value: V) -> V {
        core::mem::replace(self.get_mut(), value)
    }

    /// Removes the entry and returns its value.
    pub fn remove(self) -> V {
        self.remove_entry().1
    }

    /// Removes the entry and returns `(key, value)`.
    pub fn remove_entry(self) -> (K, V) {
        self.map.ctrl[self.idx] = CTRL_TOMBSTONE;
        self.map.len -= 1;
        self.map.tombstones += 1;
        self.map.slots[self.idx].take().expect("occupied")
    }
}

/// View into a vacant entry in an [`FxMap`].
pub struct FxVacantEntry<'a, K, V> {
    map: &'a mut FxMap<K, V>,
    key: K,
}

impl<'a, K: Hash + Eq, V> FxVacantEntry<'a, K, V> {
    /// Reference to the key that would be inserted.
    #[must_use]
    pub fn key(&self) -> &K {
        &self.key
    }

    /// Consumes the entry and returns the key.
    #[must_use]
    pub fn into_key(self) -> K {
        self.key
    }

    /// Inserts `value` and returns a mutable reference to it.
    pub fn insert(self, value: V) -> &'a mut V {
        self.map.reserve(1);
        let (idx, tag, reused_tombstone) = self.map.find_insert_slot(&self.key);
        if reused_tombstone {
            self.map.tombstones -= 1;
        }
        self.map.ctrl[idx] = tag;
        self.map.slots[idx] = Some((self.key, value));
        self.map.len += 1;
        &mut self.map.slots[idx].as_mut().expect("just inserted").1
    }
}

impl<'a, K: Hash + Eq, V> FxEntry<'a, K, V> {
    /// Ensures a value is in the entry by inserting `default` if vacant.
    pub fn or_insert(self, default: V) -> &'a mut V {
        match self {
            Self::Occupied(e) => e.into_mut(),
            Self::Vacant(e) => e.insert(default),
        }
    }

    /// Ensures a value is in the entry by calling `default` if vacant.
    pub fn or_insert_with<F: FnOnce() -> V>(self, default: F) -> &'a mut V {
        match self {
            Self::Occupied(e) => e.into_mut(),
            Self::Vacant(e) => e.insert(default()),
        }
    }

    /// Ensures a value is in the entry by calling `default` with the key if vacant.
    pub fn or_insert_with_key<F: FnOnce(&K) -> V>(self, default: F) -> &'a mut V {
        match self {
            Self::Occupied(e) => e.into_mut(),
            Self::Vacant(e) => {
                let value = default(e.key());
                e.insert(value)
            }
        }
    }

    /// Ensures a value is in the entry by inserting `V::default()` if vacant.
    pub fn or_default(self) -> &'a mut V
    where
        V: Default,
    {
        self.or_insert_with(V::default)
    }

    /// Provides in-place mutable access to an occupied entry before any potential inserts.
    #[must_use]
    pub fn and_modify<F: FnOnce(&mut V)>(mut self, f: F) -> Self {
        if let Self::Occupied(ref mut e) = self {
            f(e.get_mut());
        }
        self
    }

    /// Reference to the entry's key.
    #[must_use]
    pub fn key(&self) -> &K {
        match self {
            Self::Occupied(e) => e.key(),
            Self::Vacant(e) => e.key(),
        }
    }
}

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for FxMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Hash + Eq, V: PartialEq> PartialEq for FxMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().all(|(k, v)| other.get(k) == Some(v))
    }
}

impl<K: Hash + Eq, V: Eq> Eq for FxMap<K, V> {}

impl<K, Q, V> Index<&Q> for FxMap<K, V>
where
    K: Eq + Hash + Borrow<Q>,
    Q: Eq + Hash + ?Sized,
{
    type Output = V;

    #[inline]
    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("no entry found for key")
    }
}

impl<K: Hash + Eq, V> FromIterator<(K, V)> for FxMap<K, V> {
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let iter = iter.into_iter();
        let mut map = Self::with_capacity(iter.size_hint().0);
        for (k, v) in iter {
            map.insert(k, v);
        }
        map
    }
}

impl<K: Hash + Eq, V, const N: usize> From<[(K, V); N]> for FxMap<K, V> {
    fn from(arr: [(K, V); N]) -> Self {
        arr.into_iter().collect()
    }
}

impl<K: Hash + Eq, V> Extend<(K, V)> for FxMap<K, V> {
    fn extend<T: IntoIterator<Item = (K, V)>>(&mut self, iter: T) {
        let iter = iter.into_iter();
        let lower = iter.size_hint().0;
        if lower > 0 {
            self.reserve(lower);
        }
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

/// Owned deterministic iterator over an [`FxMap`].
pub struct FxMapIntoIter<K, V> {
    inner: alloc::vec::IntoIter<Option<(K, V)>>,
    remaining: usize,
}

impl<K, V> Iterator for FxMapIntoIter<K, V> {
    type Item = (K, V);

    fn next(&mut self) -> Option<(K, V)> {
        if self.remaining == 0 {
            return None;
        }
        if let Some(pair) = self.inner.by_ref().flatten().next() {
            self.remaining -= 1;
            return Some(pair);
        }
        None
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<K, V> ExactSizeIterator for FxMapIntoIter<K, V> {}

impl<K, V> IntoIterator for FxMap<K, V> {
    type Item = (K, V);
    type IntoIter = FxMapIntoIter<K, V>;

    fn into_iter(self) -> Self::IntoIter {
        FxMapIntoIter {
            inner: self.slots.into_iter(),
            remaining: self.len,
        }
    }
}

impl<'a, K, V> IntoIterator for &'a FxMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = FxMapIter<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        FxMapIter {
            inner: self.slots.iter(),
            remaining: self.len,
        }
    }
}

/// Borrowing deterministic iterator over an [`FxMap`].
pub struct FxMapIter<'a, K, V> {
    inner: core::slice::Iter<'a, Option<(K, V)>>,
    remaining: usize,
}

impl<'a, K, V> Iterator for FxMapIter<'a, K, V> {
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

impl<K, V> ExactSizeIterator for FxMapIter<'_, K, V> {}

impl<'a, K, V> IntoIterator for &'a mut FxMap<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = FxMapIterMut<'a, K, V>;

    fn into_iter(self) -> Self::IntoIter {
        FxMapIterMut {
            inner: self.slots.iter_mut(),
            remaining: self.len,
        }
    }
}

/// Mutable borrowing deterministic iterator over an [`FxMap`].
pub struct FxMapIterMut<'a, K, V> {
    inner: core::slice::IterMut<'a, Option<(K, V)>>,
    remaining: usize,
}

impl<'a, K, V> Iterator for FxMapIterMut<'a, K, V> {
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

impl<K, V> ExactSizeIterator for FxMapIterMut<'_, K, V> {}

/// Deterministic open-addressing hash set backed by [`FxMap`] (`ADR-0011`).
#[derive(Clone)]
pub struct FxSet<K> {
    map: FxMap<K, ()>,
}

impl<K> Default for FxSet<K> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<K> FxSet<K> {
    /// Creates an empty set without allocating.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { map: FxMap::new() }
    }

    /// Creates an empty set pre-sized for at least `capacity` elements.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: FxMap::with_capacity(capacity),
        }
    }

    /// Number of elements.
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

    /// Deterministic iterator over elements.
    pub fn iter(&self) -> impl Iterator<Item = &K> {
        self.map.keys()
    }

    /// Drains all elements in deterministic order while retaining backing capacity.
    pub fn drain(&mut self) -> impl Iterator<Item = K> + '_ {
        self.map.drain().map(|(k, ())| k)
    }
}

impl<K: Hash + Eq> FxSet<K> {
    /// Reserves capacity for at least `additional` more elements.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.map.reserve(additional);
    }

    /// Shrinks backing capacity to fit the current number of elements.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.map.shrink_to_fit();
    }

    /// Shrinks backing capacity with a lower bound of `min_capacity`.
    #[inline]
    pub fn shrink_to(&mut self, min_capacity: usize) {
        self.map.shrink_to(min_capacity);
    }

    /// Inserts `value`; returns `true` if newly inserted, `false` if already present.
    #[inline]
    pub fn insert(&mut self, value: K) -> bool {
        self.map.insert(value, ()).is_none()
    }

    /// Whether `value` is present.
    #[inline]
    #[must_use]
    pub fn contains<Q>(&self, value: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.contains_key(value)
    }

    /// Returns a reference to the stored element equal to `value`, if present.
    #[inline]
    #[must_use]
    pub fn get<Q>(&self, value: &Q) -> Option<&K>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.map.get_key_value(value).map(|(k, ())| k)
    }

    /// Removes `value`; returns `true` if it was present.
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

    /// Returns whether `self` and `other` have no elements in common.
    #[must_use]
    pub fn is_disjoint(&self, other: &Self) -> bool {
        if self.len() <= other.len() {
            self.iter().all(|v| !other.contains(v))
        } else {
            other.iter().all(|v| !self.contains(v))
        }
    }

    /// Returns whether every element of `self` is in `other`.
    #[must_use]
    pub fn is_subset(&self, other: &Self) -> bool {
        self.len() <= other.len() && self.iter().all(|v| other.contains(v))
    }

    /// Elements present in `self` but not `other`.
    pub fn difference<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a K> {
        self.iter().filter(|v| !other.contains(*v))
    }

    /// Elements present in both `self` and `other`.
    pub fn intersection<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a K> {
        self.iter().filter(|v| other.contains(*v))
    }

    /// Elements present in either `self` or `other`.
    pub fn union<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a K> {
        self.iter().chain(other.difference(self))
    }
}

impl<K: fmt::Debug> fmt::Debug for FxSet<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl<K: Hash + Eq> PartialEq for FxSet<K> {
    fn eq(&self, other: &Self) -> bool {
        self.map == other.map
    }
}

impl<K: Hash + Eq> Eq for FxSet<K> {}

impl<K: Hash + Eq> FromIterator<K> for FxSet<K> {
    fn from_iter<T: IntoIterator<Item = K>>(iter: T) -> Self {
        let iter = iter.into_iter();
        let mut set = Self::with_capacity(iter.size_hint().0);
        for v in iter {
            set.insert(v);
        }
        set
    }
}

impl<K: Hash + Eq, const N: usize> From<[K; N]> for FxSet<K> {
    fn from(arr: [K; N]) -> Self {
        arr.into_iter().collect()
    }
}

impl<K: Hash + Eq> Extend<K> for FxSet<K> {
    fn extend<T: IntoIterator<Item = K>>(&mut self, iter: T) {
        let iter = iter.into_iter();
        let lower = iter.size_hint().0;
        if lower > 0 {
            self.reserve(lower);
        }
        for v in iter {
            self.insert(v);
        }
    }
}

/// Owned deterministic iterator over an [`FxSet`].
pub struct FxSetIntoIter<K>(FxMapIntoIter<K, ()>);

impl<K> Iterator for FxSetIntoIter<K> {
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

impl<K> ExactSizeIterator for FxSetIntoIter<K> {}

impl<K> IntoIterator for FxSet<K> {
    type Item = K;
    type IntoIter = FxSetIntoIter<K>;

    fn into_iter(self) -> Self::IntoIter {
        FxSetIntoIter(self.map.into_iter())
    }
}

impl<'a, K> IntoIterator for &'a FxSet<K> {
    type Item = &'a K;
    type IntoIter = FxSetIter<'a, K>;

    fn into_iter(self) -> Self::IntoIter {
        FxSetIter((&self.map).into_iter())
    }
}

/// Borrowing deterministic iterator over an [`FxSet`].
pub struct FxSetIter<'a, K>(FxMapIter<'a, K, ()>);

impl<'a, K> Iterator for FxSetIter<'a, K> {
    type Item = &'a K;

    #[inline]
    fn next(&mut self) -> Option<&'a K> {
        self.0.next().map(|(k, ())| k)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<K> ExactSizeIterator for FxSetIter<'_, K> {}

#[cfg(test)]
mod tests {
    use super::{FxMap, FxSet};

    #[test]
    fn fx_map_and_set_handle_zero_reserve_and_partial_drain_cleanly() {
        let mut map: FxMap<u64, u64> = FxMap::with_capacity(0);
        map.reserve(0);
        assert!(map.is_empty());

        for i in 0..40u64 {
            map.insert(i, i * 3);
        }
        {
            let mut d = map.drain();
            assert!(d.next().is_some());
        }
        assert!(map.is_empty());
        assert_eq!(map.iter().count(), 0);
        map.shrink_to(1);
        for i in 100..120u64 {
            assert_eq!(map.insert(i, i), None);
        }
        assert_eq!(map.len(), 20);
        for i in 0..40u64 {
            assert_eq!(map.get(&i), None);
        }

        let mut set: FxSet<u64> = FxSet::with_capacity(0);
        set.reserve(0);
        for i in 0..24u64 {
            assert!(set.insert(i));
        }
        {
            let mut d = set.drain();
            assert!(d.next().is_some());
        }
        assert!(set.is_empty());
        assert_eq!(set.iter().count(), 0);
        set.shrink_to(1);
        assert!(set.insert(999));
        assert_eq!(set.len(), 1);
    }
}
