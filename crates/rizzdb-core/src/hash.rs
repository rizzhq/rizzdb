//! In-memory hashing (`ADR-0011`, `ADR-0105`): unkeyed [`FxHasher`] / [`FxMap`] / [`FxSet`] for
//! internal trusted identifiers, pure-Rust `#![no_std]` keyed SipHash-1-3 ([`SipHasher13`] /
//! [`SipMap`]) for shared cross-session caches, and per-statement keyed [`FoldHasher`] /
//! [`FoldMap`] / [`FoldSet`] for query-operator tables over untrusted user data (zero OS entropy
//! in simulation, `RandomState`-free).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::borrow::Borrow;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::Index;

/// Monomorphized key-hashing strategy used by `crate::open_table::OpenTable`.
pub trait TableHash: Clone {
    /// Computes a 64-bit hash digest for `key`.
    fn hash_key<K: Hash + ?Sized>(&self, key: &K) -> u64;
}

/// Zero-sized unkeyed [`FxHasher`] strategy for internal trusted ID maps.
#[derive(Clone, Copy, Debug, Default)]
pub struct FxHash;

impl TableHash for FxHash {
    #[inline]
    fn hash_key<K: Hash + ?Sized>(&self, key: &K) -> u64 {
        fx_hash_one(key)
    }
}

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
// Pure-Rust #![no_std] keyed SipHash-1-3 (ADR-0105, ADR-0011)
// ---------------------------------------------------------------------------

/// Streaming SipHash-1-3 keyed with a 128-bit `(k0, k1)` secret (`ADR-0105`).
#[derive(Clone, Copy)]
pub struct SipHasher13 {
    v0: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    length: usize,
    tail: u64,
    ntail: usize,
}

impl SipHasher13 {
    /// Creates a SipHash-1-3 hasher initialized with the 128-bit key `(k0, k1)`.
    #[inline]
    #[must_use]
    pub const fn new_with_keys(k0: u64, k1: u64) -> Self {
        Self {
            v0: 0x736f_6d65_7073_6575 ^ k0,
            v1: 0x646f_7261_6e64_6f6d ^ k1,
            v2: 0x6c79_6765_6e65_7261 ^ k0,
            v3: 0x7465_6462_7974_6573 ^ k1,
            length: 0,
            tail: 0,
            ntail: 0,
        }
    }

    #[inline]
    fn sipround(&mut self) {
        self.v0 = self.v0.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(13);
        self.v1 ^= self.v0;
        self.v0 = self.v0.rotate_left(32);
        self.v2 = self.v2.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(16);
        self.v3 ^= self.v2;
        self.v0 = self.v0.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(21);
        self.v3 ^= self.v0;
        self.v2 = self.v2.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(17);
        self.v1 ^= self.v2;
        self.v2 = self.v2.rotate_left(32);
    }

    #[inline]
    fn compress(&mut self, m: u64) {
        self.v3 ^= m;
        self.sipround();
        self.v0 ^= m;
    }
}

impl Hasher for SipHasher13 {
    #[inline]
    fn write(&mut self, mut msg: &[u8]) {
        self.length = self.length.wrapping_add(msg.len());
        if msg.is_empty() {
            return;
        }
        if self.ntail > 0 {
            let need = 8 - self.ntail;
            let take = msg.len().min(need);
            for (i, &b) in msg[..take].iter().enumerate() {
                self.tail |= u64::from(b) << ((self.ntail + i) * 8);
            }
            self.ntail += take;
            if self.ntail < 8 {
                return;
            }
            let word = self.tail;
            self.tail = 0;
            self.ntail = 0;
            self.compress(word);
            msg = &msg[take..];
        }
        let (chunks, rem) = msg.as_chunks::<8>();
        for &word in chunks {
            self.compress(u64::from_le_bytes(word));
        }
        if !rem.is_empty() {
            let mut t = 0u64;
            for (i, &b) in rem.iter().enumerate() {
                t |= u64::from(b) << (i * 8);
            }
            self.tail = t;
            self.ntail = rem.len();
        }
    }

    #[inline]
    fn finish(&self) -> u64 {
        let mut st = *self;
        let b = ((st.length as u64 & 0xff) << 56) | st.tail;
        st.compress(b);
        st.v2 ^= 0xff;
        st.sipround();
        st.sipround();
        st.sipround();
        st.v0 ^ st.v1 ^ st.v2 ^ st.v3
    }
}

/// Computes SipHash-1-3 over raw `bytes` using the 128-bit key `(k0, k1)`.
#[inline]
#[must_use]
pub fn sip_hash_13(k0: u64, k1: u64, bytes: &[u8]) -> u64 {
    let mut h = SipHasher13::new_with_keys(k0, k1);
    h.write(bytes);
    h.finish()
}

/// Computes a keyed SipHash-1-3 digest for `key` using `seed`.
#[inline]
#[must_use]
pub fn sip_hash_one<K: Hash + ?Sized>(seed: (u64, u64), key: &K) -> u64 {
    let mut h = SipHasher13::new_with_keys(seed.0, seed.1);
    key.hash(&mut h);
    h.finish()
}

/// Keyed SipHash-1-3 [`TableHash`] strategy for shared cross-session caches.
#[derive(Clone, Copy, Debug)]
pub struct SipHash13 {
    k0: u64,
    k1: u64,
}

impl SipHash13 {
    /// Creates a [`SipHash13`] strategy keyed with `(seed.0, seed.1)`.
    #[inline]
    #[must_use]
    pub const fn new(seed: (u64, u64)) -> Self {
        Self {
            k0: seed.0,
            k1: seed.1,
        }
    }
}

impl TableHash for SipHash13 {
    #[inline]
    fn hash_key<K: Hash + ?Sized>(&self, key: &K) -> u64 {
        sip_hash_one((self.k0, self.k1), key)
    }
}

/// Deterministically derives a per-statement 128-bit hash seed from `engine_seed` and a
/// monotonic statement `nonce` using domain-separated SipHash-1-3 (`ADR-0011`, `ADR-0105`).
#[inline]
#[must_use]
pub fn derive_stmt_seed(engine_seed: (u64, u64), nonce: u64) -> (u64, u64) {
    let n = nonce.to_le_bytes();
    let mut lo = [0u8; 9];
    lo[0] = 0x00;
    lo[1..].copy_from_slice(&n);
    let mut hi = [0u8; 9];
    hi[0] = 0x01;
    hi[1..].copy_from_slice(&n);
    (
        sip_hash_13(engine_seed.0, engine_seed.1, &lo),
        sip_hash_13(engine_seed.0, engine_seed.1, &hi),
    )
}

// ---------------------------------------------------------------------------
// Keyed FoldHasher (fast per-statement non-invertible folded multiply)
// ---------------------------------------------------------------------------

const FOLD_INIT_MIX: u64 = 0x243f_6a88_85a3_08d3;
const FOLD_MULT_MIX: u64 = 0x517c_c1b7_2722_0a95;

/// Computes the 64-bit XOR-fold of the full 128-bit product `a * b`.
#[inline]
#[must_use]
pub const fn folded_mul(a: u64, b: u64) -> u64 {
    let m = (a as u128).wrapping_mul(b as u128);
    #[allow(clippy::cast_possible_truncation)]
    let out = (m as u64) ^ ((m >> 64) as u64);
    out
}

/// Derives a non-degenerate `(init, mult)` pair from `seed`, guaranteeing non-zero `init` and odd
/// `mult` excluding `1` and `u64::MAX` for all `(u64, u64)` inputs.
#[inline]
#[must_use]
pub const fn fold_seed_pair(seed: (u64, u64)) -> (u64, u64) {
    let raw_init = seed.0 ^ FOLD_INIT_MIX;
    let init = if raw_init == 0 {
        FOLD_INIT_MIX
    } else {
        raw_init
    };
    let raw_mult = (seed.1 ^ FOLD_MULT_MIX) | 1;
    let mult = if raw_mult == 1 || raw_mult == u64::MAX {
        FOLD_MULT_MIX | 1
    } else {
        raw_mult
    };
    (init, mult)
}

/// Fast per-statement keyed hasher using non-invertible 128-bit folded multiplication and byte
/// length mixing (`ADR-0105`).
#[derive(Clone, Copy, Debug)]
pub struct FoldHasher {
    state: u64,
    mult: u64,
}

impl FoldHasher {
    /// Creates a [`FoldHasher`] keyed with `seed` (guarded against zero/degenerate seeds).
    #[inline]
    #[must_use]
    pub const fn with_seed(seed: (u64, u64)) -> Self {
        let (state, mult) = fold_seed_pair(seed);
        Self { state, mult }
    }

    #[inline]
    #[must_use]
    fn from_pair(state: u64, mult: u64) -> Self {
        Self { state, mult }
    }
}

impl Default for FoldHasher {
    #[inline]
    fn default() -> Self {
        Self::with_seed((0, 0))
    }
}

impl Hasher for FoldHasher {
    #[inline]
    fn finish(&self) -> u64 {
        folded_mul(self.state ^ self.mult, self.mult)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.write_u64(bytes.len() as u64);
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &word in chunks {
            self.write_u64(u64::from_le_bytes(word));
        }
        if !rem.is_empty() {
            let mut word = [0u8; 8];
            word[..rem.len()].copy_from_slice(rem);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.write_u64(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.write_u64(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.state = folded_mul(self.state ^ i, self.mult);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }

    #[inline]
    fn write_u128(&mut self, i: u128) {
        #[allow(clippy::cast_possible_truncation)]
        let lo = i as u64;
        #[allow(clippy::cast_possible_truncation)]
        let hi = (i >> 64) as u64;
        self.write_u64(lo);
        self.write_u64(hi);
    }
}

/// Computes a keyed [`FoldHasher`] digest for `key` using `seed`.
#[inline]
#[must_use]
pub fn fold_hash_one<K: Hash + ?Sized>(seed: (u64, u64), key: &K) -> u64 {
    let mut h = FoldHasher::with_seed(seed);
    key.hash(&mut h);
    h.finish()
}

/// Keyed [`FoldHasher`] [`TableHash`] strategy for per-query operator hash tables.
#[derive(Clone, Copy, Debug)]
pub struct FoldHash {
    state: u64,
    mult: u64,
}

impl FoldHash {
    /// Creates a [`FoldHash`] strategy keyed with `seed`.
    #[inline]
    #[must_use]
    pub const fn new(seed: (u64, u64)) -> Self {
        let (state, mult) = fold_seed_pair(seed);
        Self { state, mult }
    }
}

impl Default for FoldHash {
    #[inline]
    fn default() -> Self {
        Self::new((0, 0))
    }
}

impl TableHash for FoldHash {
    #[inline]
    fn hash_key<K: Hash + ?Sized>(&self, key: &K) -> u64 {
        let mut h = FoldHasher::from_pair(self.state, self.mult);
        key.hash(&mut h);
        h.finish()
    }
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
            table: OpenTable::from_empty_parts(vec![CTRL_EMPTY; buckets], slots, FxHash),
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

// ---------------------------------------------------------------------------
// Keyed SipMap<K, V> (shared cross-session caches, SipHash-1-3)
// ---------------------------------------------------------------------------

type VecOpenTable<K, V, H> = OpenTable<Vec<u8>, Vec<Option<(K, V)>>, H>;

/// Keyed open-addressing hash map backed by [`SipHash13`] (`ADR-0105`, `ADR-0011`).
#[derive(Clone)]
pub struct SipMap<K, V> {
    table: VecOpenTable<K, V, SipHash13>,
}

impl<K, V> SipMap<K, V> {
    /// Creates an empty map keyed with `seed` without allocating.
    #[inline]
    #[must_use]
    pub const fn with_seed(seed: (u64, u64)) -> Self {
        Self {
            table: OpenTable::from_empty_parts_const(SipHash13::new(seed)),
        }
    }

    /// Creates an empty map keyed with `seed` and pre-sized for at least `capacity` entries.
    #[must_use]
    pub fn with_capacity_and_seed(capacity: usize, seed: (u64, u64)) -> Self {
        if capacity == 0 {
            return Self::with_seed(seed);
        }
        let buckets = capacity_for_entries(capacity).expect("SipMap capacity overflow");
        let mut slots = Vec::with_capacity(buckets);
        slots.resize_with(buckets, || None);
        Self {
            table: OpenTable::from_empty_parts(
                vec![CTRL_EMPTY; buckets],
                slots,
                SipHash13::new(seed),
            ),
        }
    }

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

    /// Clears all entries without releasing backing capacity.
    #[inline]
    pub fn clear(&mut self) {
        self.table.clear();
    }
}

impl<K: Hash + Eq, V> SipMap<K, V> {
    fn rehash(&mut self, new_cap: usize) {
        debug_assert!(new_cap.is_power_of_two() && new_cap >= MIN_TABLE_CAP);
        let new_ctrl = vec![CTRL_EMPTY; new_cap];
        let mut new_slots = Vec::with_capacity(new_cap);
        new_slots.resize_with(new_cap, || None);
        self.table.install_rehashed(new_ctrl, new_slots);
    }

    /// Reserves capacity for at least `additional` more entries without rehashing.
    pub fn reserve(&mut self, additional: usize) {
        if let Some(new_cap) = self
            .table
            .target_rehash_cap(additional)
            .expect("SipMap capacity overflow")
        {
            self.rehash(new_cap);
        }
    }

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

    /// Removes `key` from the map and returns its value, if present.
    #[inline]
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.table.remove(key)
    }

    /// Deterministic iterator over `(&K, &V)` pairs in bucket order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.table.iter()
    }
}

// ---------------------------------------------------------------------------
// Keyed FoldMap<K, V> and FoldSet<K> (per-query untrusted-data tables)
// ---------------------------------------------------------------------------

pub use crate::open_table::{
    TableDrain as FoldMapDrain, TableIter as FoldMapIter, TableIterMut as FoldMapIterMut,
};

/// Keyed open-addressing hash map backed by [`FoldHasher`] (`ADR-0105`, `ADR-0011`).
///
/// Query operators over untrusted user data construct this with [`FoldMap::with_seed`] using the
/// statement's `Resources::hash_seed()`. [`Default`] uses deterministic seed `(0, 0)` (still
/// non-degenerate via [`fold_seed_pair`]) for standalone tests.
#[derive(Clone)]
pub struct FoldMap<K, V> {
    table: VecOpenTable<K, V, FoldHash>,
}

impl<K, V> Default for FoldMap<K, V> {
    #[inline]
    fn default() -> Self {
        Self::with_seed((0, 0))
    }
}

impl<K, V> FoldMap<K, V> {
    /// Creates an empty map keyed with `seed` without allocating.
    #[inline]
    #[must_use]
    pub const fn with_seed(seed: (u64, u64)) -> Self {
        Self {
            table: OpenTable::from_empty_parts_const(FoldHash::new(seed)),
        }
    }

    /// Creates an empty map keyed with `seed` and pre-sized for at least `capacity` entries.
    #[must_use]
    pub fn with_capacity_and_seed(capacity: usize, seed: (u64, u64)) -> Self {
        if capacity == 0 {
            return Self::with_seed(seed);
        }
        let buckets = capacity_for_entries(capacity).expect("FoldMap capacity overflow");
        let mut slots = Vec::with_capacity(buckets);
        slots.resize_with(buckets, || None);
        Self {
            table: OpenTable::from_empty_parts(
                vec![CTRL_EMPTY; buckets],
                slots,
                FoldHash::new(seed),
            ),
        }
    }
}

impl<K: Hash + Eq, V> FoldMap<K, V> {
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
            .expect("FoldMap capacity overflow")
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

    /// Shrinks backing capacity to fit the current number of entries while keeping the seed.
    pub fn shrink_to_fit(&mut self) {
        self.shrink_to(0);
    }

    /// Shrinks backing capacity with a lower bound of `min_capacity` while keeping the seed.
    pub fn shrink_to(&mut self, min_capacity: usize) {
        let needed = self.table.len().max(min_capacity);
        if needed == 0 {
            let hasher = self.table.hasher;
            self.table = OpenTable::from_empty_parts_const(hasher);
            return;
        }
        if needed >= self.table.bucket_count() {
            return;
        }
        let target = capacity_for_entries(needed).expect("FoldMap capacity overflow");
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

    /// Returns a [`FoldEntry`] for in-place lookup/insertion of `key`.
    pub fn entry(&mut self, key: K) -> FoldEntry<'_, K, V> {
        if let Some(idx) = self.table.find_slot(&key) {
            FoldEntry::Occupied(FoldOccupiedEntry { map: self, idx })
        } else {
            FoldEntry::Vacant(FoldVacantEntry { map: self, key })
        }
    }
}

impl_open_map_common!(
    map = FoldMap,
    into_iter = FoldMapIntoIter,
    iter = FoldMapIter,
    iter_mut = FoldMapIterMut,
    drain = FoldMapDrain,
    slots_wrap = Vec,
    doc_name = "FoldMap"
);

/// Entry API for [`FoldMap`].
pub enum FoldEntry<'a, K, V> {
    /// An occupied entry.
    Occupied(FoldOccupiedEntry<'a, K, V>),
    /// A vacant entry.
    Vacant(FoldVacantEntry<'a, K, V>),
}

/// View into an occupied entry in a [`FoldMap`].
pub struct FoldOccupiedEntry<'a, K, V> {
    map: &'a mut FoldMap<K, V>,
    idx: usize,
}

impl<'a, K, V> FoldOccupiedEntry<'a, K, V> {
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

/// View into a vacant entry in a [`FoldMap`].
pub struct FoldVacantEntry<'a, K, V> {
    map: &'a mut FoldMap<K, V>,
    key: K,
}

impl<'a, K: Hash + Eq, V> FoldVacantEntry<'a, K, V> {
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

impl<'a, K: Hash + Eq, V> FoldEntry<'a, K, V> {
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
}

impl<K, Q, V> Index<&Q> for FoldMap<K, V>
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

impl<K: Hash + Eq, V> Extend<(K, V)> for FoldMap<K, V> {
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

/// Keyed open-addressing hash set backed by [`FoldMap`] (`ADR-0105`, `ADR-0011`).
#[derive(Clone)]
pub struct FoldSet<K> {
    map: FoldMap<K, ()>,
}

impl<K> Default for FoldSet<K> {
    #[inline]
    fn default() -> Self {
        Self::with_seed((0, 0))
    }
}

impl<K> FoldSet<K> {
    /// Creates an empty set keyed with `seed` without allocating.
    #[inline]
    #[must_use]
    pub const fn with_seed(seed: (u64, u64)) -> Self {
        Self {
            map: FoldMap::with_seed(seed),
        }
    }

    /// Creates an empty set keyed with `seed` and pre-sized for at least `capacity` elements.
    #[must_use]
    pub fn with_capacity_and_seed(capacity: usize, seed: (u64, u64)) -> Self {
        Self {
            map: FoldMap::with_capacity_and_seed(capacity, seed),
        }
    }

    /// Drains all elements in deterministic order while retaining backing capacity.
    pub fn drain(&mut self) -> impl Iterator<Item = K> + '_ {
        self.map.drain().map(|(k, ())| k)
    }
}

impl<K: Hash + Eq> FoldSet<K> {
    /// Reserves capacity for at least `additional` more elements.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.map.reserve(additional);
    }

    /// Shrinks backing capacity to fit the current number of elements while keeping the seed.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.map.shrink_to_fit();
    }

    /// Inserts `value`; returns `true` if newly inserted, `false` if already present.
    #[inline]
    pub fn insert(&mut self, value: K) -> bool {
        self.map.insert(value, ()).is_none()
    }
}

impl_open_set_common!(
    set = FoldSet,
    into_iter = FoldSetIntoIter,
    map_into_iter = FoldMapIntoIter,
    doc_name = "FoldSet"
);

impl<K: Hash + Eq> Extend<K> for FoldSet<K> {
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

impl<'a, K> IntoIterator for &'a FoldSet<K> {
    type Item = &'a K;
    type IntoIter = FoldSetIter<'a, K>;

    fn into_iter(self) -> Self::IntoIter {
        FoldSetIter((&self.map).into_iter())
    }
}

/// Borrowing deterministic iterator over a [`FoldSet`].
pub struct FoldSetIter<'a, K>(FoldMapIter<'a, K, ()>);

impl<'a, K> Iterator for FoldSetIter<'a, K> {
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

impl<K> ExactSizeIterator for FoldSetIter<'_, K> {}

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeSet;
    use alloc::vec::Vec;
    use core::hash::Hasher;

    use super::{
        FOLD_INIT_MIX, FOLD_MULT_MIX, FoldHasher, FoldMap, FoldSet, FxHasher, FxMap, FxSet,
        SipHasher13, SipMap, derive_stmt_seed, fold_hash_one, fold_seed_pair, fx_hash_one,
        sip_hash_13, sip_hash_one,
    };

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

    #[test]
    fn siphash13_matches_reference_vectors_and_streaming_chunks() {
        // Key = [0x00, 0x01, ..., 0x0f] little-endian.
        let k0 = u64::from_le_bytes([0, 1, 2, 3, 4, 5, 6, 7]);
        let k1 = u64::from_le_bytes([8, 9, 10, 11, 12, 13, 14, 15]);
        let vectors: &[(usize, u64)] = &[
            (0, 0xabac_0158_050f_c4dc),
            (1, 0xc9f4_9bf3_7d57_ca93),
            (7, 0xd392_7d98_9bb1_1140),
            (8, 0x3690_9511_8d29_9a8e),
            (9, 0x25a4_8eb3_6c06_3de4),
            (15, 0xd320_d86d_2a51_9956),
            (16, 0xcc4f_dd1a_7d90_8b66),
            (31, 0x2370_dd1f_8c21_d1bc),
            (32, 0x8115_7b6c_16a7_b60d),
            (63, 0x9d19_9062_b7bb_b3a8),
        ];
        for &(len, expected) in vectors {
            let msg: Vec<u8> = (0..len).map(|i| i as u8).collect();
            assert_eq!(sip_hash_13(k0, k1, &msg), expected, "len={len}");

            // Streaming byte-by-byte and finish idempotence must match one-shot.
            let mut h = SipHasher13::new_with_keys(k0, k1);
            for chunk in msg.chunks(3) {
                h.write(chunk);
            }
            assert_eq!(h.finish(), expected, "chunked len={len}");
            assert_eq!(h.finish(), expected, "idempotent finish len={len}");
        }

        // Cross-check (0, 0) key outputs verified against SipHash-1-3 reference.
        assert_eq!(sip_hash_13(0, 0, b""), 0xd1fb_a762_150c_532c);
        assert_eq!(sip_hash_13(0, 0, b"hello"), 0xe2e7_7b41_cb4e_1f9e);
        assert_eq!(sip_hash_13(0, 0, b"01234567"), 0xda3d_cedf_84ea_6cc6);
        assert_eq!(
            sip_hash_13(0, 0, b"0123456789abcdef"),
            0x1d42_b30f_7e06_0c24
        );
    }

    #[test]
    fn distinct_seeds_break_fx_hasher_collisions() {
        // Construct keys that collide identically in FxHasher::write by cancelling the first
        // word's contribution with the second word (`rotate_left(5)`).
        const FX_MUL: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let mut pairs = Vec::with_capacity(64);
        let target = {
            let mut h = FxHasher::default();
            h.write_u64(0);
            h.write_u64(0);
            h.state()
        };
        // Newton's method for modular inverse of FX_MUL mod 2^64.
        let inv = {
            let mut x = 1u64;
            for _ in 0..6 {
                x = x.wrapping_mul(2u64.wrapping_sub(FX_MUL.wrapping_mul(x)));
            }
            x
        };
        let rhs = target.wrapping_mul(inv);
        for a in 0..64u64 {
            let mut h = FxHasher::default();
            h.write_u64(a);
            // Solve `(h.state().rotate_left(5) ^ b) * FX_MUL == target` mod 2^64.
            let b = h.state().rotate_left(5) ^ rhs;
            pairs.push((a, b));
            assert_eq!(fx_hash_one(&(a, b)), fx_hash_one(&(0u64, 0u64)));
        }

        let seed_a = derive_stmt_seed((0x1111_2222_3333_4444, 0x5555_6666_7777_8888), 0);
        let seed_b = derive_stmt_seed((0x1111_2222_3333_4444, 0x5555_6666_7777_8888), 1);
        assert_ne!(seed_a, seed_b);

        let sip_a: BTreeSet<u64> = pairs.iter().map(|k| sip_hash_one(seed_a, k)).collect();
        let sip_b: BTreeSet<u64> = pairs.iter().map(|k| sip_hash_one(seed_b, k)).collect();
        let fold_a: BTreeSet<u64> = pairs.iter().map(|k| fold_hash_one(seed_a, k)).collect();
        let fold_b: BTreeSet<u64> = pairs.iter().map(|k| fold_hash_one(seed_b, k)).collect();

        assert!(sip_a.len() >= 60, "sip_a cardinality={}", sip_a.len());
        assert!(sip_b.len() >= 60, "sip_b cardinality={}", sip_b.len());
        assert!(fold_a.len() >= 60, "fold_a cardinality={}", fold_a.len());
        assert!(fold_b.len() >= 60, "fold_b cardinality={}", fold_b.len());
        assert_ne!(sip_a, sip_b);
        assert_ne!(fold_a, fold_b);
    }

    #[test]
    fn fold_hasher_guards_zero_seed_and_mixes_length_and_seed() {
        let zero_vals: BTreeSet<u64> = (0..64u64).map(|k| fold_hash_one((0, 0), &k)).collect();
        assert_eq!(zero_vals.len(), 64);

        // Degenerate seed inputs (init XOR to 0, raw_mult == 1 or u64::MAX) must still yield
        // non-degenerate multipliers and strong bit diffusion.
        for bad_s1 in [FOLD_MULT_MIX, FOLD_MULT_MIX ^ 1, FOLD_MULT_MIX ^ u64::MAX] {
            let degen = (FOLD_INIT_MIX, bad_s1);
            let (init, mult) = fold_seed_pair(degen);
            assert_ne!(init, 0);
            assert_eq!(mult & 1, 1);
            assert_ne!(mult, 1);
            assert_ne!(mult, u64::MAX);

            let degen_vals: BTreeSet<u64> = (0..64u64).map(|k| fold_hash_one(degen, &k)).collect();
            assert_eq!(degen_vals.len(), 64);

            for k in [0u64, 1, 7, 42] {
                let diff = fold_hash_one(degen, &k) ^ fold_hash_one(degen, &(k + 1));
                assert!(
                    diff.count_ones() >= 16,
                    "poor bit diffusion for bad_s1={bad_s1:#x}, k={k}: {} bits",
                    diff.count_ones()
                );
            }
        }

        // Length sensitivity prevents trailing-zero byte slices from colliding.
        let mut h1 = FoldHasher::with_seed((1, 2));
        h1.write(&[1u8]);
        let mut h2 = FoldHasher::with_seed((1, 2));
        h2.write(&[1u8, 0u8]);
        let mut h3 = FoldHasher::with_seed((1, 2));
        h3.write(&[]);
        assert_ne!(h1.finish(), h2.finish());
        assert_ne!(h1.finish(), h3.finish());
        assert_ne!(h2.finish(), h3.finish());

        // Distinct seeds produce distinct digests.
        assert_ne!(
            fold_hash_one((1, 2), &"rizzdb"),
            fold_hash_one((3, 4), &"rizzdb")
        );
    }

    #[test]
    fn keyed_maps_and_sets_preserve_crud_and_rehash_parity_across_seeds() {
        let seed_a = (0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210);
        let seed_b = (0xdead_beef_cafe_babe, 0x1357_9bdf_2468_ace0);

        let mut sip_a = SipMap::with_seed(seed_a);
        let mut sip_b = SipMap::with_capacity_and_seed(4, seed_b);
        let mut fold_a = FoldMap::with_seed(seed_a);
        let mut fold_b = FoldMap::with_capacity_and_seed(4, seed_b);
        let mut set_a = FoldSet::with_seed(seed_a);
        let mut set_b = FoldSet::with_seed(seed_b);

        for i in 0..100u64 {
            assert_eq!(sip_a.insert(i, i * 2), None);
            assert_eq!(sip_b.insert(i, i * 2), None);
            assert_eq!(fold_a.insert(i, i * 2), None);
            assert_eq!(fold_b.insert(i, i * 2), None);
            assert!(set_a.insert(i));
            assert!(set_b.insert(i));
        }
        // Overwrite and delete + tombstone reuse across rehashes.
        for i in (0..100u64).step_by(3) {
            assert_eq!(sip_a.insert(i, i * 5), Some(i * 2));
            assert_eq!(sip_b.insert(i, i * 5), Some(i * 2));
            assert_eq!(fold_a.insert(i, i * 5), Some(i * 2));
            assert_eq!(fold_b.insert(i, i * 5), Some(i * 2));
        }
        for i in (0..100u64).step_by(2) {
            assert_eq!(sip_a.remove(&i), sip_b.remove(&i));
            assert_eq!(fold_a.remove(&i), fold_b.remove(&i));
            assert_eq!(set_a.remove(&i), set_b.remove(&i));
        }
        for i in 100..160u64 {
            sip_a.insert(i, i);
            sip_b.insert(i, i);
            fold_a.insert(i, i);
            fold_b.insert(i, i);
            set_a.insert(i);
            set_b.insert(i);
        }

        assert_eq!(fold_a, fold_b);
        assert_eq!(set_a, set_b);
        assert_eq!(sip_a.len(), sip_b.len());
        for i in 0..160u64 {
            assert_eq!(sip_a.get(&i), sip_b.get(&i));
            assert_eq!(fold_a.get(&i), sip_a.get(&i));
            assert_eq!(set_a.contains(&i), sip_a.get(&i).is_some());
        }

        let order_a: Vec<u64> = fold_a.keys().copied().collect();
        let order_b: Vec<u64> = fold_b.keys().copied().collect();
        assert_ne!(
            order_a, order_b,
            "different seeds should reorder bucket layout"
        );

        // Clearing and shrinking to 0 must preserve the seed.
        fold_a.clear();
        fold_a.shrink_to_fit();
        fold_b.clear();
        fold_b.shrink_to_fit();
        for i in 0..32u64 {
            fold_a.insert(i, i);
            fold_b.insert(i, i);
        }
        assert_ne!(
            fold_a.keys().copied().collect::<Vec<_>>(),
            fold_b.keys().copied().collect::<Vec<_>>()
        );
    }
}
