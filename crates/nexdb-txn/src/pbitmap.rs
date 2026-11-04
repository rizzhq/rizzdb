//! Persistent `u64` bitmap (Phase 11 spec, "Index on a persistent root"): values chunked by
//! 2^16, one roaring container per chunk, chunks shared through `Arc` in a [`PMap`]. Cloning is
//! O(1); an insert or removal copies the shared map nodes on one path and at most one
//! container (≤ 8 KiB). `RoaringTreemap` cannot share containers between bitmaps, hence this
//! type (roaring-rs keeps them in a private `Vec`).

use std::fmt;
use std::sync::Arc;

use roaring::RoaringBitmap;

use crate::pmap::{PMap, make_mut_counted};

/// Splits `v` into its chunk key and its value within the chunk (`< 2^16`).
fn split(v: u64) -> (u64, u32) {
    (v >> 16, (v & 0xFFFF) as u32)
}

/// Nodes and containers copied on write, cumulative (see [`PBitmap::copies`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CopyCounts {
    /// `PMap` nodes copied.
    pub nodes: u64,
    /// Roaring containers (one-chunk `RoaringBitmap`s) copied.
    pub containers: u64,
}

/// A persistent set of `u64`. Invariant: no chunk is empty.
#[derive(Clone, Default)]
pub(crate) struct PBitmap {
    chunks: PMap<u64, Arc<RoaringBitmap>>,
    len: u64,
    containers_copied: u64,
}

impl PBitmap {
    /// An empty bitmap.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts `v`; returns whether it was absent. Copies nothing if it was present, else the
    /// shared nodes on one path and the chunk's container if it is shared.
    pub fn insert(&mut self, v: u64) -> bool {
        let (hi, lo) = split(v);
        let Self {
            chunks,
            len,
            containers_copied,
        } = self;
        match chunks.get(&hi) {
            Some(c) if c.contains(lo) => return false,
            Some(_) => chunks.update(hi, |c| {
                if let Some(c) = c {
                    make_mut_counted(c, containers_copied).insert(lo);
                }
                (None, ())
            }),
            None => {
                let mut c = RoaringBitmap::new();
                c.insert(lo);
                chunks.insert(hi, Arc::new(c));
            }
        }
        *len += 1;
        true
    }

    /// Removes `v`; returns whether it was present. A chunk left empty leaves the map.
    pub fn remove(&mut self, v: u64) -> bool {
        let (hi, lo) = split(v);
        let Self {
            chunks,
            len,
            containers_copied,
        } = self;
        match chunks.get(&hi) {
            Some(c) if c.contains(lo) => {
                if c.len() == 1 {
                    chunks.remove(&hi);
                } else {
                    chunks.update(hi, |c| {
                        if let Some(c) = c {
                            make_mut_counted(c, containers_copied).remove(lo);
                        }
                        (None, ())
                    });
                }
                *len -= 1;
                true
            }
            _ => false,
        }
    }

    /// Whether `v` is present.
    pub fn contains(&self, v: u64) -> bool {
        let (hi, lo) = split(v);
        self.chunks.get(&hi).is_some_and(|c| c.contains(lo))
    }

    /// The number of values.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the bitmap is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The values in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.chunks
            .iter()
            .flat_map(|(&hi, c)| c.iter().map(move |lo| (hi << 16) | u64::from(lo)))
    }

    /// `|self ∩ other|` (facet counts), without materializing the intersection.
    pub fn and_len(&self, other: &PBitmap) -> u64 {
        self.chunk_pairs(other)
            .map(|(_, a, b)| {
                if Arc::ptr_eq(a, b) {
                    a.len()
                } else {
                    a.intersection_len(b)
                }
            })
            .sum()
    }

    /// The values of `self ∩ other` in ascending order.
    pub fn iter_and<'a>(&'a self, other: &'a PBitmap) -> impl Iterator<Item = u64> + 'a {
        self.chunk_pairs(other).flat_map(|(hi, a, b)| {
            let both = if Arc::ptr_eq(a, b) {
                (**a).clone()
            } else {
                &**a & &**b
            };
            both.into_iter().map(move |lo| (hi << 16) | u64::from(lo))
        })
    }

    /// The chunks in ascending key order: `(seq >> 16, the values seq & 0xFFFF)` (the index
    /// file's layout, Phase 14).
    pub fn chunks(&self) -> impl Iterator<Item = (u64, &RoaringBitmap)> + '_ {
        self.chunks.iter().map(|(hi, c)| (*hi, &**c))
    }

    /// The number of chunks.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Appends a decoded chunk (the index file loader, Phase 14).
    ///
    /// # Panics
    ///
    /// If `key` is not above every chunk key, `chunk` is empty or holds a value `≥ 2^16`: the
    /// loader checks these (rule X7) before calling. The `≥ 2^16` check reads `max()`, which is
    /// only the chunk's maximum when it is one container of key 0: the loader checks that on
    /// the serialized bytes (X7, `index_file::one_container_of_key_zero`).
    pub fn push_chunk(&mut self, key: u64, chunk: RoaringBitmap) {
        assert!(
            self.chunks.range(key..).next().is_none(),
            "chunk keys ascending"
        );
        assert!(
            chunk.max().is_some_and(|m| m < 1 << 16),
            "a non-empty chunk below 2^16"
        );
        self.len += chunk.len();
        self.chunks.insert(key, Arc::new(chunk));
    }

    /// Heap bytes (estimate, Phase 14 `representation_bytes`): the chunk map's nodes, and per
    /// chunk its `Arc<RoaringBitmap>` allocation, its container vector (about 32 bytes per
    /// container slot, at least four slots as a vector grows) and its containers' stores
    /// (array stores by capacity, 2 bytes per slot; bitmap stores 8 KiB). O(chunks).
    pub fn heap_bytes(&self) -> usize {
        let chunk = |c: &RoaringBitmap| {
            let s = c.statistics();
            // roaring 0.10 reports array-store capacity × 4 bytes and bitmap stores in bits.
            let stores = s.n_bytes_array_containers / 2 + s.n_bytes_bitset_containers / 8;
            16 + std::mem::size_of::<RoaringBitmap>()
                + 32 * (s.n_containers as usize).max(4)
                + usize::try_from(stores).unwrap_or(usize::MAX)
        };
        self.chunks.node_bytes() + self.chunks.iter().map(|(_, c)| chunk(c)).sum::<usize>()
    }

    /// Nodes and containers copied on write so far by mutations of this bitmap and of the
    /// bitmaps it was cloned from (a mutation of an unshared bitmap copies nothing).
    pub fn copies(&self) -> CopyCounts {
        CopyCounts {
            nodes: self.chunks.copies(),
            containers: self.containers_copied,
        }
    }

    /// The chunks both bitmaps have, in key order: walks the one with fewer chunks and looks
    /// each up in the other.
    fn chunk_pairs<'a>(
        &'a self,
        other: &'a PBitmap,
    ) -> impl Iterator<Item = (u64, &'a Arc<RoaringBitmap>, &'a Arc<RoaringBitmap>)> + 'a {
        let (small, large) = if self.chunks.len() <= other.chunks.len() {
            (self, other)
        } else {
            (other, self)
        };
        small
            .chunks
            .iter()
            .filter_map(move |(hi, a)| large.chunks.get(hi).map(|b| (*hi, a, b)))
    }
}

impl fmt::Debug for PBitmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

#[cfg(all(test, not(loom)))]
impl PBitmap {
    /// Asserts the invariants: the chunk map's own, no empty chunk, values within a chunk
    /// `< 2^16`, and the cached `len` equal to the number of values.
    pub(crate) fn check_invariants(&self) {
        self.chunks.check_invariants();
        let mut count = 0;
        for (hi, c) in self.chunks.iter() {
            assert!(!c.is_empty(), "empty chunk {hi}");
            assert!(
                c.max().is_some_and(|m| m < 1 << 16),
                "chunk {hi} beyond 2^16"
            );
            count += c.len();
        }
        assert_eq!(count, self.len, "cached len");
    }

    /// Levels of the chunk map.
    pub(crate) fn height(&self) -> usize {
        self.chunks.height()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use roaring::RoaringTreemap;

    /// Values close to chunk boundaries (a few chunks, plus the top of the `u64` range), so
    /// chunks fill, empty and leave the map often.
    fn value() -> impl Strategy<Value = u64> {
        let bases = prop_oneof![
            Just(0u64),
            Just(1 << 16),
            Just(2 << 16),
            Just(5 << 16),
            Just(1 << 40),
            Just(u64::MAX - (1 << 16) + 1),
        ];
        (bases, -4i64..4).prop_map(|(base, off)| base.wrapping_add_signed(off))
    }

    #[derive(Clone, Debug)]
    enum Op {
        Insert(u64),
        Remove(u64),
    }

    fn ops() -> impl Strategy<Value = Vec<Op>> {
        prop::collection::vec(
            prop_oneof![value().prop_map(Op::Insert), value().prop_map(Op::Remove),],
            0..300,
        )
    }

    fn build(ops: &[Op]) -> (PBitmap, RoaringTreemap) {
        let mut b = PBitmap::new();
        let mut model = RoaringTreemap::new();
        for op in ops {
            match *op {
                Op::Insert(v) => assert_eq!(b.insert(v), model.insert(v)),
                Op::Remove(v) => assert_eq!(b.remove(v), model.remove(v)),
            }
            b.check_invariants();
            assert_eq!(b.len(), model.len());
        }
        (b, model)
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..nexdb_model::seed::proptest_config() })]

        /// `PBitmap` equals `RoaringTreemap` on random operations around chunk boundaries;
        /// emptied chunks leave the map (`check_invariants`) and `len` stays exact (Phase 11
        /// spec, test plan; exit criterion 4).
        #[test]
        fn matches_roaring_treemap(ops in ops(), probes in prop::collection::vec(value(), 8)) {
            let (b, model) = build(&ops);
            prop_assert!(b.iter().eq(model.iter()));
            prop_assert_eq!(b.is_empty(), model.is_empty());
            for v in probes {
                prop_assert_eq!(b.contains(v), model.contains(v));
            }
        }

        /// `and_len` and `iter_and` equal the treemap intersection, also for bitmaps that
        /// share chunks.
        #[test]
        fn intersections_match(a in ops(), b in ops(), share in any::<bool>()) {
            let (x, mx) = build(&a);
            let (mut y, mut my) = build(&b);
            if share {
                // A clone shares every chunk of `x`; mutate it on top.
                let base = x.clone();
                let mut mbase = mx.clone();
                for v in y.iter() {
                    mbase.insert(v);
                }
                y = base;
                for v in my.iter() {
                    y.insert(v);
                }
                my = mbase;
            }
            let want = &mx & &my;
            prop_assert_eq!(x.and_len(&y), want.len());
            prop_assert_eq!(y.and_len(&x), want.len());
            prop_assert!(x.iter_and(&y).eq(want.iter()));
            prop_assert!(y.iter_and(&x).eq(want.iter()));
        }
    }

    /// One insert into a shared bitmap clones exactly one container and the shared nodes of
    /// one path; the original is unchanged; a present value copies nothing.
    #[test]
    fn insert_into_shared_bitmap_clones_one_container() {
        let mut original = PBitmap::new();
        for chunk in 0..300u64 {
            for i in 0..10 {
                original.insert((chunk << 16) + i * 7);
            }
        }
        let height = u64::try_from(original.height()).expect("small");
        let mut copy = original.clone();
        let before = copy.copies();

        assert!(!copy.insert(150 << 16)); // present
        assert_eq!(copy.copies(), before);

        assert!(copy.insert((150 << 16) + 1));
        let after = copy.copies();
        assert_eq!(after.containers - before.containers, 1);
        assert!(after.nodes - before.nodes <= height);
        assert!(!original.contains((150 << 16) + 1));
        assert_eq!(original.len(), 3_000);
        assert_eq!(copy.len(), 3_001);

        // The same container again: now unshared.
        assert!(copy.insert((150 << 16) + 2));
        assert_eq!(copy.copies(), after);
        copy.check_invariants();
        original.check_invariants();
    }

    /// Removing the last value of a chunk removes the chunk; `len` stays exact.
    #[test]
    fn emptied_chunk_leaves_the_map() {
        let mut b = PBitmap::new();
        for v in [1, (1 << 16) + 5, (2 << 16) + 9] {
            b.insert(v);
        }
        assert_eq!(b.chunks.len(), 3);
        let shared = b.clone();
        assert!(b.remove((1 << 16) + 5));
        assert!(!b.remove((1 << 16) + 5));
        assert_eq!(b.chunks.len(), 2);
        assert_eq!(b.len(), 2);
        assert_eq!(b.copies().containers, 0);
        b.check_invariants();
        assert!(b.iter().eq([1, (2 << 16) + 9]));
        assert_eq!(shared.len(), 3);
        assert!(shared.contains((1 << 16) + 5));
    }
}
