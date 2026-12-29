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

use crate::open_table::{
    CTRL_EMPTY, MIN_TABLE_CAP, OpenTable, capacity_for_entries, impl_open_map_common,
    impl_open_set_common,
};

pub use crate::open_table::{
    TableDrain as FxMapDrain, TableIter as FxMapIter, TableIterMut as FxMapIterMut,
};

/// Deterministic open-addressing hash map backed by [`FxHasher`] (`ADR-0011`).
///
/// Replaces `std::collections::HashMap` in engine crates so hashing uses zero OS entropy
/// (`RandomState`), iteration order is identical across runs, and the collection compiles under
/// `no_std` + `alloc`. For fallible memory-budgeted tables, use [`crate::TrackedHashMap`].
#[derive(Clone)]
pub struct FxMap<K, V> {
    table: OpenTable<Vec<u8>, Vec<Option<(K, V)>>>,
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
            table: OpenTable::new_vec(),
        }
    }

    /// Creates an empty map pre-sized for at least `capacity` entries without rehashing.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        if capacity == 0 {
            return Self::new();
        }
        let buckets = capacity_for_entries(capacity).expect("FxMap capacity overflow");
        let mut slots = Vec::with_capacity(buckets);
        slots.resize_with(buckets, || None);
        Self {
            table: OpenTable::from_empty_parts(vec![CTRL_EMPTY; buckets], slots),
        }
    }
}

impl<K: Hash + Eq, V> FxMap<K, V> {
    fn rehash(&mut self, new_cap: usize) {
        debug_assert!(new_cap.is_power_of_two() && new_cap >= MIN_TABLE_CAP);
        let new_ctrl = vec![CTRL_EMPTY; new_cap];
        let mut new_slots = Vec::with_capacity(new_cap);
        new_slots.resize_with(new_cap, || None);
        self.table.install_rehashed(new_ctrl, new_slots);
    }

    fn try_rehash(&mut self, new_cap: usize) -> Result<(), alloc::collections::TryReserveError> {
        debug_assert!(new_cap.is_power_of_two() && new_cap >= MIN_TABLE_CAP);
        let mut new_ctrl = Vec::new();
        new_ctrl.try_reserve_exact(new_cap)?;
        new_ctrl.resize(new_cap, CTRL_EMPTY);
        let mut new_slots = Vec::new();
        new_slots.try_reserve_exact(new_cap)?;
        new_slots.resize_with(new_cap, || None);
        self.table.install_rehashed(new_ctrl, new_slots);
        Ok(())
    }

    /// Reserves capacity for at least `additional` more entries without rehashing.
    pub fn reserve(&mut self, additional: usize) {
        if let Some(new_cap) = self
            .table
            .target_rehash_cap(additional)
            .expect("FxMap capacity overflow")
        {
            self.rehash(new_cap);
        }
    }

    /// Fallibly reserves capacity for at least `additional` more entries without aborting on OOM.
    pub fn try_reserve(
        &mut self,
        additional: usize,
    ) -> Result<(), ::alloc::collections::TryReserveError> {
        let Some(new_cap) = self.table.target_rehash_cap(additional).map_err(|_| {
            let mut v = Vec::<u8>::new();
            match v.try_reserve_exact(usize::MAX) {
                Err(err) => err,
                Ok(()) => unreachable!("usize::MAX allocation always overflows capacity"),
            }
        })?
        else {
            return Ok(());
        };
        self.try_rehash(new_cap)
    }

    /// Shrinks backing capacity to fit the current number of entries.
    pub fn shrink_to_fit(&mut self) {
        self.shrink_to(0);
    }

    /// Shrinks backing capacity with a lower bound of `min_capacity`.
    pub fn shrink_to(&mut self, min_capacity: usize) {
        let needed = self.table.len().max(min_capacity);
        if needed == 0 {
            self.table = OpenTable::new_vec();
            return;
        }
        if needed >= self.table.bucket_count() {
            return;
        }
        let target = capacity_for_entries(needed).expect("FxMap capacity overflow");
        if target < self.table.bucket_count() {
            self.rehash(target);
        }
    }

    /// Inserts `(key, value)`, returning the previous value if `key` was present.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if let Some(idx) = self.table.find_slot(&key)
            && let Some((_, existing)) = self.table.slot_mut(idx)
        {
            return Some(core::mem::replace(existing, value));
        }
        self.reserve(1);
        let _ = self.table.insert_new_within_capacity(key, value);
        None
    }

    /// Returns an [`FxEntry`] for in-place lookup/insertion of `key`.
    pub fn entry(&mut self, key: K) -> FxEntry<'_, K, V> {
        if let Some(idx) = self.table.find_slot(&key) {
            FxEntry::Occupied(FxOccupiedEntry { map: self, idx })
        } else {
            FxEntry::Vacant(FxVacantEntry { map: self, key })
        }
    }
}

impl_open_map_common!(
    map = FxMap,
    into_iter = FxMapIntoIter,
    iter = FxMapIter,
    iter_mut = FxMapIterMut,
    drain = FxMapDrain,
    slots_wrap = Vec,
    doc_name = "FxMap"
);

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
        &self.map.table.slot_ref(self.idx).expect("occupied").0
    }

    /// Reference to the entry's value.
    #[must_use]
    pub fn get(&self) -> &V {
        &self.map.table.slot_ref(self.idx).expect("occupied").1
    }

    /// Mutable reference to the entry's value.
    #[must_use]
    pub fn get_mut(&mut self) -> &mut V {
        &mut self.map.table.slot_mut(self.idx).expect("occupied").1
    }

    /// Converts the entry into a mutable reference to its value.
    #[must_use]
    pub fn into_mut(self) -> &'a mut V {
        &mut self.map.table.slot_mut(self.idx).expect("occupied").1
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
        self.map.table.remove_at(self.idx).expect("occupied")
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
        let idx = self.map.table.insert_new_within_capacity(self.key, value);
        &mut self.map.table.slot_mut(idx).expect("just inserted").1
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

impl_open_set_common!(
    set = FxSet,
    into_iter = FxSetIntoIter,
    map_into_iter = FxMapIntoIter,
    doc_name = "FxSet"
);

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
        map.shrink_to(usize::MAX);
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
        set.shrink_to(usize::MAX);
        assert!(set.insert(999));
        assert_eq!(set.len(), 1);
    }
}
