//! What readers, the index task, GC and the writer share for one index, and the
//! run-wide statistics.

use std::borrow::Cow;
use std::sync::atomic::AtomicUsize;

use rizzdb_core::{IndexDef, Row, SnapshotInterval, Timestamp, Value};

use crate::rep::{HasLower, Lifecycle, RepShared, Root};
use rizzdb_base::locks::{LockClass, LockStats};

use crate::root::IndexRoot;

impl HasLower for IndexRoot {
    fn lower(&self) -> Timestamp {
        self.lower
    }
}
/// **Test support**: a prune hook as the index holds it: called with a batch's row sequences.
#[cfg(feature = "testing")]
pub type BatchHook = Box<dyn FnMut(&[u64]) + Send>;

/// What readers, the index task, GC and the writer share for one index.
pub struct IndexShared {
    /// The index definition.
    pub def: IndexDef,
    /// The definition's positions (columns and bands).
    pub positions: Vec<rizzdb_core::BitmapColumn>,
    /// Per position: its column's default (`TableDef::default_of`), the value of a stored row
    /// too short to hold the column (fixed: an index is on live slots).
    pub defaults: Vec<Value>,
    /// Per position: the code of its default (its band if banded).
    pub default_codes: Vec<Value>,
    /// Root cell, `applied`, lifecycle, epoch.
    pub rep: RepShared<IndexRoot>,
    /// **Test only:** runs between a prune batch's selection and its keep-set capture, with
    /// the batch's row sequences (it names no engine type; the engine wraps its `PruneHook`).
    #[cfg(feature = "testing")]
    pub prune_hook: std::sync::Mutex<Option<BatchHook>>,
    /// `IndexWriter::tables_bytes` at the last publication (`Engine::representation_bytes`;
    /// Relaxed, an estimate).
    pub tables_bytes: std::sync::atomic::AtomicU64,
    /// Published `IndexRoot` heap estimate at the last publication (`O(1)`, zeroed on
    /// disconnect/reset; Relaxed).
    pub root_bytes: std::sync::atomic::AtomicU64,
    /// Dirty-set heap estimate across all positions at the last publication (`dirty_since` +
    /// `dirty_values` writer maps + `PositionRoot::{dirty, dirty_by_ts}`, zeroed on
    /// disconnect/reset; Relaxed).
    pub dirty_bytes: std::sync::atomic::AtomicU64,
    /// Per position: highest horizon `H` (`min(H, authority.lower)`) at which a complete prune
    /// pass examined every dirty row at or below `H` without skipping any row; zeroed on
    /// attach/disconnect/reset so repeated maintenance ticks under a held snapshot do not rescan D.
    pub pruned_through: Vec<std::sync::atomic::AtomicU64>,
    /// Per position: rows that entered its dirty set `D_p` since the index was registered or
    /// the engine opened, across rebuilds (`Engine::index_dirty_inserts` sums them;
    /// measurement; Relaxed).
    pub dirty_inserts: Vec<std::sync::atomic::AtomicU64>,
    /// Per position (ADR-0031): mutations the attached writer skipped at the position because
    /// they keep the row's code there, since the index was registered or the engine opened,
    /// across rebuilds (`Engine::index_unchanged_skips` sums them; measurement; Relaxed).
    /// Patches that do not name the position's column are not counted, nor skips of a private
    /// writer (handover catch-up and attach tail) while the index is not `Attached`.
    pub unchanged_skips: Vec<std::sync::atomic::AtomicU64>,
    /// Per position: prune installs into the root and the rows they took out of `D_p`, since
    /// the index was registered or the engine opened (measurement; Relaxed).
    pub prune_installs: Vec<std::sync::atomic::AtomicU64>,
    /// See [`Self::prune_installs`].
    pub rows_cleaned: Vec<std::sync::atomic::AtomicU64>,
}

impl IndexShared {
    /// A `Registered` index with an empty root; `defaults` are its positions' column defaults
    /// (what rows stored before a column's `ADD` hold in it).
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
            root_bytes: std::sync::atomic::AtomicU64::new(0),
            dirty_bytes: std::sync::atomic::AtomicU64::new(0),
            pruned_through: counters(),
            dirty_inserts: counters(),
            unchanged_skips: counters(),
            prune_installs: counters(),
            rows_cleaned: counters(),
            positions,
        }
    }

    /// Resets per-position `pruned_through` watermarks (on attach, disconnect, or rebuild reset).
    pub fn reset_pruned_through(&self) {
        for h in &self.pruned_through {
            h.store(0, std::sync::atomic::Ordering::Release);
        }
    }

    /// Clears cached memory estimates and per-position prune watermarks on disconnect or reset.
    pub fn clear_cached_bytes(&self) {
        self.tables_bytes
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.root_bytes
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.dirty_bytes
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.reset_pruned_through();
    }

    /// [`Self::new`] with the defaults of `table`, the index's table.
    pub fn of(def: IndexDef, table: &rizzdb_core::TableDef) -> Self {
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

    /// The code a value of position `p`'s column has at `p`, or its band if `p` is banded
    /// (borrowed when unbanded).
    #[inline]
    pub(crate) fn code_of<'v>(&self, p: usize, v: &'v Value) -> Cow<'v, Value> {
        match &self.positions[p].bands {
            None => Cow::Borrowed(v),
            Some(b) => Cow::Owned(b.band_value(v)),
        }
    }

    /// The code of a stored row at position `p`: its column's value or band, or the default's
    /// code for a row too short to hold the column.
    #[inline]
    pub(crate) fn row_code<'r>(&'r self, p: usize, row: &'r Row) -> Cow<'r, Value> {
        match row.values().get(self.positions[p].column.index()) {
            Some(v) => self.code_of(p, v),
            None => Cow::Borrowed(&self.default_codes[p]),
        }
    }

    /// **Test support**: `Self::row_code`, the code of `row` at position `p` (its value, or its
    /// band).
    #[cfg(feature = "testing")]
    pub fn test_row_code<'r>(&'r self, p: usize, row: &'r Row) -> Cow<'r, Value> {
        self.row_code(p, row)
    }

    /// The sum of per-position counters.
    pub fn sum(counters: &[std::sync::atomic::AtomicU64]) -> u64 {
        counters
            .iter()
            .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
            .sum()
    }

    /// `[lower, visible]` while `Attached` with a live root and `lower ≤ visible`, else `None`
    /// (`visible`: a `visible_ts` the caller loaded first).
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
    /// Disconnects of an attached index after a failed synchronous apply (a full commit-stream
    /// queue no longer disconnects an attached index).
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
    /// Prune passes ended by an authority read error in the keep-set capture; the next pass
    /// retries.
    pub prune_read_errors: AtomicUsize,
    /// Batch rows a prune install skipped because a commit changed them after their keep-set
    /// was captured (RFC 8.4 per-row rule).
    pub prune_rows_skipped: AtomicUsize,
    /// Prune passes GC skipped because the index's task held its maintenance mutex.
    pub prunes_busy: AtomicUsize,
    /// Index task steps that pruned because a position's D was large (the per-position size
    /// trigger): one per task step, however many positions it prunes.
    pub size_prunes: AtomicUsize,
    /// Prune passes that shed an attached index's dirty set past a held `version_horizon` up to
    /// `visible_ts` because dirty-set memory exceeded `EngineConfig::max_index_dirty_bytes`.
    pub dirty_shed_prunes: AtomicUsize,
    /// Rows that left D in a prune install.
    pub rows_cleaned: AtomicUsize,
    /// Candidates in the dirty set, rechecked against the row store.
    pub rechecked: AtomicUsize,
    /// Index scans whose columns came from the table's store (the only source).
    pub store_fetches: AtomicUsize,
    /// Index roots captured by `Txn::bitmap_estimate` and `Txn::facet_candidates_estimate`, one
    /// per root (the planner's plan-time cost; a query the primary-key or ordered-index rule
    /// answers captures none).
    pub estimate_captures: AtomicUsize,
    /// Rows the handover builds read from their table, once per row for every position of an
    /// index (one build scan).
    pub build_rows_read: AtomicUsize,
    /// Index roots captured by the reads that build facet sets (`Txn::facet_counts_filtered`,
    /// `Txn::bitmap_scan`, `Txn::facet_candidates` and their `try_` forms), one per involved
    /// index and call; not the estimates' captures (a measurement counter).
    pub facet_root_captures: AtomicUsize,
    /// Entries asked of the storage by ordered-index reads, the sum of every chunk's `max` (a
    /// work counter).
    pub ordered_entries_asked: AtomicUsize,
}
