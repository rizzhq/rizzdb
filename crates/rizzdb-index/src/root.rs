//! The published data readers own: one index root and its positions (ADR-0033), and the bit
//! helpers that write a position's bitmaps.

use rizzdb_core::{Timestamp, Value};

use crate::pbitmap::PBitmap;
use crate::pmap::PMap;

/// One position's state in a root (ADR-0033 decision 2): its bitmaps, D and D's timestamp
/// order.
#[derive(Clone, Default)]
pub struct PositionRoot {
    /// Code (value, or band of a banded position) → `RowId.sequence` of every row that may
    /// hold it at a covered snapshot (superset, ADR-0008).
    pub bitmaps: PMap<Value, PBitmap>,
    /// D: rows whose bits may be inexact for some covered snapshot; every row
    /// outside D has exactly the bit of its visible code.
    pub dirty: PBitmap,
    /// D by the last commit that touched each row: prune batches (rows last touched at or
    /// below the horizon) are selected from a root, without the commit section.
    pub dirty_by_ts: PMap<(Timestamp, u64), ()>,
    /// Sum of `PBitmap::approx_heap_bytes` across `bitmaps` (`O(1)` commit-section estimate).
    pub(crate) bitmaps_approx_bytes: usize,
}

impl PositionRoot {
    /// Heap bytes of the position (estimate): the value map's nodes (values and bitmap heads
    /// inline), per value its bitmap ([`PBitmap::heap_bytes`]); D and its timestamp map's
    /// nodes. One pass over the value map, the chunk maps and the nodes: O(values + chunks),
    /// no lock. A value's string is not counted here: the key shares its `Arc` with the
    /// writer's interned value, which `IndexWriter::tables_bytes` counts (avoiding double
    /// counting). A string the index shares with rows held in memory (the reference authority's)
    /// is still counted, so the figure is an upper bound there.
    pub(crate) fn heap_bytes_inner(&self) -> usize {
        let bitmaps: usize = self.bitmaps.iter().map(|(_, b)| b.heap_bytes()).sum();
        self.bitmaps.node_bytes()
            + bitmaps
            + self.dirty.heap_bytes()
            + self.dirty_by_ts.node_bytes()
    }

    /// O(1) heap estimate for commit-section root accounting.
    pub(crate) fn approx_heap_bytes(&self) -> usize {
        self.bitmaps.approx_node_bytes()
            + self.bitmaps_approx_bytes
            + self.dirty.approx_heap_bytes()
            + self.dirty_by_ts.approx_node_bytes()
    }

    /// Inserts a pre-built value bitmap (used by the index file loader), updating
    /// `bitmaps_approx_bytes`.
    pub(crate) fn insert_loaded_bitmap(&mut self, value: Value, bitmap: PBitmap) {
        let added = bitmap.approx_heap_bytes();
        if let Some(old) = self.bitmaps.insert(value, bitmap) {
            self.bitmaps_approx_bytes -= old.approx_heap_bytes();
        }
        self.bitmaps_approx_bytes += added;
    }

    /// **Test support**: the position's heap bytes (`heap_bytes_inner`, which
    /// `IndexRoot::heap_bytes` sums), for the tests of the estimate.
    #[cfg(feature = "testing")]
    pub fn heap_bytes(&self) -> usize {
        self.heap_bytes_inner()
    }
}

/// What readers load: one index state, published by one commit or prune install (ADR-0033):
/// one root for every position of the index, so a capture is one load; `lower` and `rows`
/// are index-wide.
#[derive(Clone)]
pub struct IndexRoot {
    /// The positions' states, in the definition's order (a `std` `Arc`: plain shared data,
    /// cloned on write by the writer, never a synchronization point).
    pub positions: std::sync::Arc<[PositionRoot]>,
    /// Coverage lower bound: the build's `Tb`, raised by prune installs (of any position).
    pub lower: Timestamp,
    /// Rows whose latest version is a row (the size trigger's `bitmap rows`).
    pub rows: u64,
}

impl Default for IndexRoot {
    /// One empty position.
    fn default() -> Self {
        Self::empty_inner(1, Timestamp::ZERO)
    }
}

impl IndexRoot {
    /// **Test support**: a root of `positions` empty positions at `lower` (`empty_inner`, which
    /// the writer and the exact roots build from).
    #[cfg(feature = "testing")]
    pub fn empty(positions: usize, lower: Timestamp) -> Self {
        Self::empty_inner(positions, lower)
    }

    /// A root of `positions` empty positions at `lower`.
    pub(crate) fn empty_inner(positions: usize, lower: Timestamp) -> Self {
        Self {
            positions: (0..positions).map(|_| PositionRoot::default()).collect(),
            lower,
            rows: 0,
        }
    }

    /// Position `p` (`p` below the definition's position count).
    #[inline]
    pub fn position(&self, p: usize) -> &PositionRoot {
        &self.positions[p]
    }

    /// Heap bytes of the root (estimate, for `representation_bytes`): the positions
    /// slice's allocation and the sum of its positions' (`PositionRoot::heap_bytes_inner`).
    pub fn heap_bytes(&self) -> usize {
        self.positions.len() * std::mem::size_of::<PositionRoot>()
            + self
                .positions
                .iter()
                .map(PositionRoot::heap_bytes_inner)
                .sum::<usize>()
    }

    /// O(1) heap estimate of the root for commit-section accounting.
    pub fn approx_heap_bytes(&self) -> usize {
        self.positions.len() * std::mem::size_of::<PositionRoot>()
            + self
                .positions
                .iter()
                .map(PositionRoot::approx_heap_bytes)
                .sum::<usize>()
    }
}

/// Position `p` of `positions` for a write, cloned first if a published root shares it (each
/// position's maps are persistent, so the clone is O(positions)).
pub(crate) fn position_mut(
    positions: &mut std::sync::Arc<[PositionRoot]>,
    p: usize,
) -> &mut PositionRoot {
    &mut std::sync::Arc::make_mut(positions)[p]
}

/// Sets `seq`'s bit for `v` (a path copy and at most one container if it was absent).
/// Returns the containers copied and whether the bit was absent.
#[inline]
pub(crate) fn insert_bit(pos: &mut PositionRoot, v: &Value, seq: u64) -> (u64, bool) {
    if pos.bitmaps.get(v).is_some_and(|b| b.contains(seq)) {
        return (0, false);
    }
    let approx = &mut pos.bitmaps_approx_bytes;
    let copied = pos.bitmaps.update(v.clone(), |b| match b {
        Some(b) => {
            let before = b.copies().containers;
            let bytes_before = b.approx_heap_bytes();
            b.insert(seq);
            *approx = *approx + b.approx_heap_bytes() - bytes_before;
            (None, b.copies().containers - before)
        }
        None => {
            let mut b = PBitmap::new();
            b.insert(seq);
            *approx += b.approx_heap_bytes();
            (Some(b), 0)
        }
    });
    (copied, true)
}

/// Clears `seq`'s bit for `v`; an emptied bitmap leaves the map. Returns the containers
/// copied and whether the bit was present.
#[inline]
pub(crate) fn remove_bit(pos: &mut PositionRoot, v: &Value, seq: u64) -> (u64, bool) {
    if !pos.bitmaps.get(v).is_some_and(|b| b.contains(seq)) {
        return (0, false);
    }
    let approx = &mut pos.bitmaps_approx_bytes;
    let (copied, empty) = pos.bitmaps.update(v.clone(), |b| {
        let b = b.expect("present");
        let before = b.copies().containers;
        let bytes_before = b.approx_heap_bytes();
        b.remove(seq);
        if b.is_empty() {
            *approx -= bytes_before;
        } else {
            *approx = *approx + b.approx_heap_bytes() - bytes_before;
        }
        (None, (b.copies().containers - before, b.is_empty()))
    });
    if empty {
        pos.bitmaps.remove(v);
    }
    (copied, true)
}
