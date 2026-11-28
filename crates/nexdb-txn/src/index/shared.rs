//! What readers, the index task, GC and the writer share for one index; the
//! run-wide statistics and the engine's index map.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;

use nexdb_core::{IndexDef, IndexId, Row, SnapshotInterval, Timestamp, Value};

use crate::root::{HasLower, Lifecycle, RepShared, Root};
use nexdb_base::locks::{LockClass, LockStats};
use nexdb_base::sync::{Arc, RwLock};

use super::IndexRoot;
#[cfg(doc)]
use super::IndexWriter;

impl HasLower for IndexRoot {
    fn lower(&self) -> Timestamp {
        self.lower
    }
}
/// A prune hook as the index holds it: called with a batch's row sequences (Phase 29c, B9).
#[cfg(feature = "testing")]
pub type BatchHook = Box<dyn FnMut(&[u64]) + Send>;

/// What readers, the index task, GC and the writer share for one index.
pub(crate) struct IndexShared {
    /// The index definition.
    pub def: IndexDef,
    /// Phase 24b: the definition's positions (columns and bands).
    pub positions: Vec<nexdb_core::BitmapColumn>,
    /// Phase 16, per position: its column's default (`TableDef::default_of`), the value of a
    /// stored row too short to hold the column (fixed: an index is on live slots).
    pub defaults: Vec<Value>,
    /// Phase 24b (M5), per position: the code of its default (its band if banded).
    pub default_codes: Vec<Value>,
    /// Root cell, `applied`, lifecycle, epoch.
    pub rep: RepShared<IndexRoot>,
    /// **Test only:** runs between a prune batch's selection and its keep-set capture, with
    /// the batch's row sequences (Phase 29c, B9: it names no engine type; the engine wraps
    /// its `PruneHook`).
    #[cfg(feature = "testing")]
    pub prune_hook: std::sync::Mutex<Option<BatchHook>>,
    /// [`IndexWriter::tables_bytes`] at the last publication (`Engine::representation_bytes`;
    /// Relaxed, an estimate).
    pub tables_bytes: std::sync::atomic::AtomicU64,
    /// Per position: rows that entered its dirty set `D_p` since the index was registered or
    /// the engine opened, across rebuilds (`Engine::index_dirty_inserts` sums them;
    /// measurement, Phase 22 item 0 and Phase 24b; Relaxed).
    pub dirty_inserts: Vec<std::sync::atomic::AtomicU64>,
    /// Phase 24 (ADR 0031), per position: mutations the attached writer skipped at the
    /// position because they keep the row's code there, since the index was registered or
    /// the engine opened, across rebuilds (`Engine::index_unchanged_skips` sums them;
    /// measurement; Relaxed). Patches that do not name the position's column are not
    /// counted, nor skips of a private writer (handover catch-up and attach tail) while the
    /// index is not `Attached`.
    pub unchanged_skips: Vec<std::sync::atomic::AtomicU64>,
    /// Phase 24b (review of items 9–10, M2), per position: prune installs into the root and
    /// the rows they took out of `D_p`, since the index was registered or the engine opened
    /// (measurement; Relaxed).
    pub prune_installs: Vec<std::sync::atomic::AtomicU64>,
    /// See [`Self::prune_installs`].
    pub rows_cleaned: Vec<std::sync::atomic::AtomicU64>,
}

impl IndexShared {
    /// A `Registered` index with an empty root; `defaults` are its positions' column defaults
    /// (what rows stored before a column's `ADD` hold in it, Phase 16).
    pub fn new(def: IndexDef, defaults: Vec<Value>) -> Self {
        debug_assert!(
            !def.is_ordered(),
            "a bitmap index (`bitmap_positions` is empty for an ordered one)"
        );
        let positions = def.bitmap_positions().to_vec();
        debug_assert_eq!(positions.len(), defaults.len(), "one default per position");
        let default_codes = positions
            .iter()
            .zip(&defaults)
            .map(|(p, d)| p.code_of(d))
            .collect();
        let counters = || {
            (0..positions.len())
                .map(|_| std::sync::atomic::AtomicU64::new(0))
                .collect()
        };
        Self {
            def,
            defaults,
            default_codes,
            rep: RepShared::new(LockClass::Index),
            #[cfg(feature = "testing")]
            prune_hook: std::sync::Mutex::new(None),
            tables_bytes: std::sync::atomic::AtomicU64::new(0),
            dirty_inserts: counters(),
            unchanged_skips: counters(),
            prune_installs: counters(),
            rows_cleaned: counters(),
            positions,
        }
    }

    /// [`Self::new`] with the defaults of `table`, the index's table.
    pub fn of(def: IndexDef, table: &nexdb_core::TableDef) -> Self {
        debug_assert!(
            !def.is_ordered(),
            "a bitmap index (`bitmap_positions` is empty for an ordered one)"
        );
        let defaults = def
            .bitmap_positions()
            .iter()
            .map(|p| table.default_of(p.column).clone())
            .collect();
        Self::new(def, defaults)
    }

    /// Phase 24b (M5): the code a value of position `p`'s column has at `p`, its band if `p`
    /// is banded (borrowed when unbanded).
    pub(crate) fn code_of<'v>(&self, p: usize, v: &'v Value) -> Cow<'v, Value> {
        match &self.positions[p].bands {
            None => Cow::Borrowed(v),
            Some(b) => Cow::Owned(b.band_value(v)),
        }
    }

    /// Phase 24b (M5): the code of a stored row at position `p`: its column's value or band,
    /// the default's code for a row too short to hold the column (Phase 16).
    pub(crate) fn row_code<'r>(&'r self, p: usize, row: &'r Row) -> Cow<'r, Value> {
        match row.values().get(self.positions[p].column.index()) {
            Some(v) => self.code_of(p, v),
            None => Cow::Borrowed(&self.default_codes[p]),
        }
    }

    /// **Test support** (Phase 29c, B16): [`Self::row_code`].
    #[cfg(feature = "testing")]
    #[cfg_attr(not(test), allow(dead_code))] // tests and loom models
    pub fn test_row_code<'r>(&'r self, p: usize, row: &'r Row) -> Cow<'r, Value> {
        self.row_code(p, row)
    }

    /// The sum of per-position counters.
    pub(crate) fn sum(counters: &[std::sync::atomic::AtomicU64]) -> u64 {
        counters
            .iter()
            .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
            .sum()
    }

    /// `[lower, visible]` while `Attached` with a live root and `lower ≤ visible`, else `None`
    /// (`visible`: a `visible_ts` the caller loaded first; Phase 21 P1a).
    pub fn coverage(&self, locks: &LockStats, visible: Timestamp) -> Option<SnapshotInterval> {
        let root = self.rep.root.load(locks);
        match (&*root, self.rep.lifecycle()) {
            // Never inverted: `None` while the lower bound is above `visible`.
            (Root::Live(r), Lifecycle::Attached) if r.lower <= visible => Some(SnapshotInterval {
                lower: r.lower,
                upper: visible,
            }),
            _ => None,
        }
    }
}

/// Run-wide counters for tests and measurements.
#[derive(Debug, Default)]
pub struct IndexStats {
    /// Bitmap builds (handover builds: initial, after a disconnect or a rebuild request).
    pub builds: AtomicUsize,
    /// Rebuild requests and disconnects of an attached index.
    pub resets: AtomicUsize,
    /// Disconnects of an attached index after a failed synchronous apply (Phase 11; a full
    /// commit-stream queue no longer disconnects an attached index).
    pub disconnects: AtomicUsize,
    /// Rebuild requests.
    pub rebuilds: AtomicUsize,
    /// Lookups and facet counts answered through the index.
    pub index_scans: AtomicUsize,
    /// Candidates rechecked.
    pub candidates: AtomicUsize,
    /// Candidates that failed the recheck.
    pub false_positives: AtomicUsize,
    /// Bits removed by pruning.
    pub bits_pruned: AtomicUsize,
    /// Bits kept by pruning only because a retained older version still has the value.
    pub bits_kept_for_older: AtomicUsize,
    /// Prune installs in which at least one bit was kept only for an older version.
    pub prune_rounds_kept_for_older: AtomicUsize,
    /// Commits applied synchronously to an attached index (with the handover's catch-up and
    /// attach tail).
    pub apply_commits: AtomicUsize,
    /// `PMap` nodes those applies path-copied (bitmaps map, D's chunk map, D's order).
    pub apply_nodes: AtomicUsize,
    /// Bitmap containers those applies copied (value bitmaps and D; each at most 8 KiB).
    pub apply_containers: AtomicUsize,
    /// Prune installs abandoned because the index was rebuilt or disconnected meanwhile.
    pub prunes_skipped: AtomicUsize,
    /// Prune passes ended by an authority read error in the keep-set capture (Phase 13b);
    /// the next pass retries.
    pub prune_read_errors: AtomicUsize,
    /// Batch rows a prune install skipped because a commit changed them after their keep-set
    /// was captured (RFC 8.4 per-row rule).
    pub prune_rows_skipped: AtomicUsize,
    /// Prune passes GC skipped because the index's task held its maintenance mutex.
    pub prunes_busy: AtomicUsize,
    /// Index task steps that pruned because a position's D was large (the size trigger, per
    /// position since Phase 24b): one per task step, however many positions it prunes.
    pub size_prunes: AtomicUsize,
    /// Rows that left D in a prune install.
    pub rows_cleaned: AtomicUsize,
    /// Candidates in the dirty set, rechecked against the row store (Phase 7c).
    pub rechecked: AtomicUsize,
    /// Index scans whose columns came from the table's store (Phase 25b: the only source).
    pub store_fetches: AtomicUsize,
    /// Phase 24 (spec exit 3): index roots captured by `Txn::bitmap_estimate` and
    /// `Txn::facet_candidates_estimate`, one per root (the planner's plan-time cost; a query
    /// the primary-key or ordered-index rule answers captures none).
    pub estimate_captures: AtomicUsize,
    /// Phase 24b (exit 2): rows the handover builds read from their table, once per row for
    /// every position of an index (one build scan).
    pub build_rows_read: AtomicUsize,
    /// Phase 24b item 0 (a measurement counter): index roots captured by the reads that build
    /// facet sets (`Txn::facet_counts_filtered`, `Txn::bitmap_scan`, `Txn::facet_candidates`
    /// and their `try_` forms), one per involved index and call; not the estimates' captures.
    pub facet_root_captures: AtomicUsize,
    /// Phase 24 item 1 (Phase 23 review, L1): entries asked of the storage by ordered-index
    /// reads, the sum of every chunk's `max` (a work counter).
    pub ordered_entries_asked: AtomicUsize,
}

/// The index map: a leaf lock; callers clone the `Arc`s they need and release it.
pub(crate) type Indexes = RwLock<BTreeMap<IndexId, Arc<IndexShared>>>;
