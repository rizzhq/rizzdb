//! Bitmap indexes as synchronous representations on a persistent root (Phase 11 spec, "Index on
//! a persistent root"; ADR 0008 as amended by ADR 0016), and the index read paths of [`Txn`].
//!
//! Every commit applies to an attached index inside the commit section ([`IndexWriter`], a
//! [`SyncWriter`]): bits, the dirty set D and D's timestamp order are path-copied into the
//! writer's next [`IndexRoot`], published through the index's root cell as one `Arc`. Readers
//! load one root and hold no lock while they read it, so bitmaps and D always come from the same
//! commit (ADR 0008: atomic capture). A new, recovered or rebuilt index is built through the
//! lifecycle handover ([`IndexBuild`]).
//!
//! Invariants (ADR 0008, Phase 7c): for every snapshot in coverage, every row whose visible
//! version has value `v` has its bit in `bitmaps[v]` (superset), and every row outside D has
//! exactly the bit of its visible value. The writer keeps per dirty row the codes it may have
//! bits for (`dirty_values`), so the per-row prune touches only the bits it removes.
//!
//! Locks: the index map is a leaf; readers take only the root cell (a leaf). The per-row prune
//! takes the index's maintenance mutex (GC by `try_lock`), reads its batch from a root and its
//! keep-sets from the authority outside every other lock, and installs under the commit section
//! (at most `work_batch` codes and [`PRUNE_INSTALL_CONTAINERS`] containers).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::atomic::AtomicUsize;

use nexdb_core::{
    Batch, ColumnId, Error, IndexDef, IndexId, Result, Row, RowId, SnapshotInterval, TableId,
    Timestamp, Value,
};
#[cfg(test)]
use nexdb_log::RowMutation;
use nexdb_log::{CommitRecord, MutationOp, Record};

use crate::EngineInner;
use crate::authority::{Applied, RetainedValues};
use crate::handover::SyncBuild;
use crate::locks::{LockClass, LockStats};
use crate::pbitmap::PBitmap;
use crate::pmap::PMap;
use crate::repr::RepId;
use crate::root::{HasLower, Lifecycle, LiveRoot, RepControl, RepShared, Root};
use crate::sync::{Arc, Ordering, RwLock, read};
use crate::synchronous::{Episode, Retired, SyncWriter, injection_point};
use crate::table::{Gc, Projection, TableReader};
use crate::txn::{Txn, WriteOp, overlay};

/// Most bitmap containers one prune install copies (about 512 KiB; Phase 11 spec, "Per-row
/// prune at `H`").
pub(crate) const PRUNE_INSTALL_CONTAINERS: u64 = 64;

/// The size trigger of the index task's prune, per position: `|D_p|` above `max(this,
/// rows / 8)`.
pub(crate) const PRUNE_TRIGGER_MIN: u64 = 4_096;

/// One position's state in a root (Phase 24b, ADR 0033 decision 2): its bitmaps, D and D's
/// timestamp order, as one index's were before.
#[derive(Clone, Default)]
pub(crate) struct PositionRoot {
    /// Code (value, or band of a banded position) → `RowId.sequence` of every row that may
    /// hold it at a covered snapshot (superset, ADR 0008).
    pub bitmaps: PMap<Value, PBitmap>,
    /// D (Phase 7c): rows whose bits may be inexact for some covered snapshot; every row
    /// outside D has exactly the bit of its visible code.
    pub dirty: PBitmap,
    /// D by the last commit that touched each row: prune batches (rows last touched at or
    /// below the horizon) are selected from a root, without the commit section.
    pub dirty_by_ts: PMap<(Timestamp, u64), ()>,
}

impl PositionRoot {
    /// Heap bytes of the position (estimate): the value map's nodes (values and bitmap heads
    /// inline), per value its bitmap ([`PBitmap::heap_bytes`]); D and its timestamp map's
    /// nodes. One pass over the value map, the chunk maps and the nodes: O(values + chunks),
    /// no lock. A value's string is not counted here: the key shares its `Arc` with the
    /// writer's interned value, which [`IndexWriter::tables_bytes`] counts (code review of
    /// item 5b, L3: it was counted twice). A string the index shares with rows held in memory
    /// (the reference authority's) is still counted, so the figure is an upper bound there.
    pub(crate) fn heap_bytes(&self) -> usize {
        let bitmaps: usize = self.bitmaps.iter().map(|(_, b)| b.heap_bytes()).sum();
        self.bitmaps.node_bytes()
            + bitmaps
            + self.dirty.heap_bytes()
            + self.dirty_by_ts.node_bytes()
    }
}

/// What readers load: one index state, published by one commit or prune install. Phase 24b
/// (ADR 0033): one root for every position of the index, so a capture is one load; `lower`
/// and `rows` are index-wide.
#[derive(Clone)]
pub(crate) struct IndexRoot {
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
        Self::empty(1, Timestamp::ZERO)
    }
}

impl HasLower for IndexRoot {
    fn lower(&self) -> Timestamp {
        self.lower
    }
}

impl IndexRoot {
    /// A root of `positions` empty positions at `lower`.
    pub(crate) fn empty(positions: usize, lower: Timestamp) -> Self {
        Self {
            positions: (0..positions).map(|_| PositionRoot::default()).collect(),
            lower,
            rows: 0,
        }
    }

    /// Position `p` (`p` below the definition's position count).
    pub(crate) fn position(&self, p: usize) -> &PositionRoot {
        &self.positions[p]
    }

    /// Heap bytes of the root (estimate, Phase 14 `representation_bytes`): the positions
    /// slice's allocation and the sum of its positions' ([`PositionRoot::heap_bytes`]).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.positions.len() * std::mem::size_of::<PositionRoot>()
            + self
                .positions
                .iter()
                .map(PositionRoot::heap_bytes)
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

/// Per-index hook run by the prune between the batch selection and the keep-set capture.
#[cfg(feature = "testing")]
pub type PruneHook = Box<dyn FnMut(&EngineInner, &[u64]) + Send>;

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
    /// **Test only:** runs between a prune batch's selection and its keep-set capture.
    #[cfg(feature = "testing")]
    prune_hook: std::sync::Mutex<Option<PruneHook>>,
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

fn bump(counter: &AtomicUsize, n: usize) {
    counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
}

/// What a prune knows about the dirty rows of a batch, by `RowId.sequence`: the values among
/// a row's retained versions at the horizon, its latest value, and whether its only retained
/// version is the one visible at the horizon (`settled`, Phase 7c spec "Dirty set"). A row
/// the authority no longer holds (reclaimed) has no entry; a row whose retained chain was too
/// long to walk in one hold is `None` and is left as it is (bits and dirty entry kept).
pub(crate) type RowKeeps = BTreeMap<u64, Option<RetainedValues>>;

/// The keep-sets of a prefix of a batch of dirty rows, captured under one authority hold.
pub(crate) struct Keeps {
    /// `C`: the authority's `applied_through` the keep-sets reflect.
    pub captured: Timestamp,
    /// The authority's prune point at the capture.
    pub pruned_at: Timestamp,
    /// The length of the examined prefix of the batch (at least 1).
    pub examined: usize,
    /// Per examined row.
    pub rows: RowKeeps,
}

/// The keep-sets of a prefix of `batch` at `horizon` (`Gc::retained_values`, at most `max`
/// retained versions walked in one hold).
pub(crate) fn row_keeps_bounded(
    authority: &dyn Gc,
    shared: &IndexShared,
    p: usize,
    horizon: Timestamp,
    batch: &[u64],
    max: usize,
) -> Result<Keeps> {
    let ids: Vec<RowId> = batch.iter().map(|seq| RowId::new(*seq)).collect();
    let position = &shared.positions[p];
    let retained =
        authority.retained_values(horizon, position.column, &shared.defaults[p], &ids, max)?;
    // Phase 24b (M5): a banded position keeps the bands of the retained values, its codes.
    let to_codes = |keep: RetainedValues| match &position.bands {
        None => keep,
        Some(b) => RetainedValues {
            values: keep.values.iter().map(|v| b.band_value(v)).collect(),
            latest: keep.latest.as_ref().map(|v| b.band_value(v)),
            settled: keep.settled,
        },
    };
    Ok(Keeps {
        captured: retained.applied_through,
        pruned_at: retained.pruned_at,
        examined: retained.examined,
        rows: retained
            .rows
            .into_iter()
            .map(|(id, keep)| (id.sequence, keep.map(to_codes)))
            .collect(),
    })
}

/// Values per page of [`ValueCodes`].
const VALUE_PAGE: usize = 1_024;

/// Value ↔ `u32` code, per index. Codes are never freed: an index interns at most `limit`
/// distinct values over its lifetime (a rebuild starts afresh); exceeding it is an assertion,
/// i.e. a disconnect (failure semantics). Freeing unused codes is a known gap (Phase 17).
///
/// Each value is stored once, in fixed pages of [`VALUE_PAGE`] (the commit section never
/// reallocates value data, only the page table); the reverse map is a `BTreeMap` from the
/// value's hash to its code(s), which grows by one node at a time instead of rehashing the
/// whole map inside the commit section (code review of items 6 and 7, finding 3).
pub(crate) struct ValueCodes {
    pages: Vec<Vec<Value>>,
    len: u32,
    by_hash: BTreeMap<u64, Codes>,
    limit: u32,
    /// Heap bytes of the interned values' strings (Text and Json).
    string_bytes: usize,
}

/// Heap bytes of a value outside its slot (Text and Json strings).
fn value_heap(v: &Value) -> usize {
    match v {
        Value::Text(s) => s.len(),
        Value::Json(j) => j.as_str().len(),
        _ => 0,
    }
}

/// The codes of the values with one hash (more than one only on a collision).
enum Codes {
    One(u32),
    Many(Vec<u32>),
}

/// A fixed-key hash of `v` (deterministic; collisions are resolved by comparing values).
fn value_hash(v: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

impl ValueCodes {
    /// No codes; at most `limit`, capped at `u32::MAX − 1` so that no code is one of the
    /// sentinels of [`LatestValues`] (`NONE = u32::MAX`, `UNKNOWN = u32::MAX − 1`).
    pub fn new(limit: u32) -> Self {
        Self {
            pages: Vec::new(),
            len: 0,
            by_hash: BTreeMap::new(),
            limit: limit.min(UNKNOWN),
            string_bytes: 0,
        }
    }

    /// Heap bytes (estimate): value pages, strings, and about 64 bytes per hash-map entry.
    pub fn heap_bytes(&self) -> usize {
        self.pages.len() * VALUE_PAGE * std::mem::size_of::<Value>()
            + self.string_bytes
            + self.by_hash.len() * 64
    }

    /// The code of `v`, if interned.
    pub fn code_of(&self, v: &Value) -> Option<u32> {
        match self.by_hash.get(&value_hash(v))? {
            Codes::One(c) => (self.value(*c) == v).then_some(*c),
            Codes::Many(cs) => cs.iter().copied().find(|c| self.value(*c) == v),
        }
    }

    /// The code of `v`, interning it.
    ///
    /// # Panics
    ///
    /// If `limit` distinct values are interned already (caught as a failed apply or build).
    pub fn intern(&mut self, v: &Value) -> u32 {
        self.try_intern(v).unwrap_or_else(|| {
            panic!(
                "engine limit: an index interns at most {} distinct values",
                self.limit
            )
        })
    }

    /// The code of `v`, interning it; `None` (nothing interned) if `limit` distinct values are
    /// interned already (the end-of-replay settle returns an error instead of panicking, code
    /// review of item 4, L3).
    pub fn try_intern(&mut self, v: &Value) -> Option<u32> {
        if let Some(code) = self.code_of(v) {
            return Some(code);
        }
        let hash = value_hash(v);
        let code = Some(self.len).filter(|c| *c < self.limit)?;
        if self.pages.last().is_none_or(|p| p.len() == VALUE_PAGE) {
            self.pages.push(Vec::with_capacity(VALUE_PAGE));
        }
        self.pages
            .last_mut()
            .expect("a page with room")
            .push(v.clone());
        self.len += 1;
        self.string_bytes += value_heap(v);
        match self.by_hash.entry(hash) {
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(Codes::One(code));
            }
            std::collections::btree_map::Entry::Occupied(mut e) => {
                let codes = e.get_mut();
                *codes = match codes {
                    Codes::One(c) => Codes::Many(vec![*c, code]),
                    Codes::Many(cs) => Codes::Many(cs.iter().copied().chain([code]).collect()),
                };
            }
        }
        Some(code)
    }

    /// The value of `code`.
    pub fn value(&self, code: u32) -> &Value {
        let code = code as usize;
        &self.pages[code / VALUE_PAGE][code % VALUE_PAGE]
    }
}

/// The "no value" code (a deleted or never inserted row).
const NONE: u32 = u32::MAX;
/// The "not resolved yet" code (Phase 14, "Index file"): the latest value of a row of a loaded
/// D before the end-of-replay settle. Only a writer loaded from a file holds it, and only until
/// [`IndexWriter::settle`]; [`ValueCodes`] never hands it out.
const UNKNOWN: u32 = u32::MAX - 1;
/// Rows per page of [`LatestValues`].
const PAGE: usize = 4_096;

/// `RowId.sequence` → code of the row's latest value, in fixed pages of 4 096 (4 B per row;
/// the commit section never reallocates row data: a new page adds one entry to the page map).
///
/// The pages are **sparse** (a map by page number): only pages holding a row exist, so the
/// memory is bounded by the rows present (at most one 16 KiB page per row, the footprint the
/// writer that wrote an index file held), not by the highest sequence. A crafted index file
/// that passes X8 with one row at `2^40` therefore costs one page, not `2^28` (code review of
/// item 4, L2).
#[derive(Default)]
pub(crate) struct LatestValues {
    pages: BTreeMap<u64, Box<[u32]>>,
    /// Rows with a known latest value (neither `NONE` nor `UNKNOWN`).
    rows: u64,
}

impl LatestValues {
    fn slot(seq: u64) -> (u64, usize) {
        let page = PAGE as u64;
        (seq / page, (seq % page) as usize)
    }

    fn raw(&self, seq: u64) -> u32 {
        let (page, i) = Self::slot(seq);
        self.pages.get(&page).map_or(NONE, |p| p[i])
    }

    /// The code of `seq`'s latest value (`None` also while it is unresolved).
    pub fn get(&self, seq: u64) -> Option<u32> {
        Some(self.raw(seq)).filter(|code| *code != NONE && *code != UNKNOWN)
    }

    /// Whether `seq`'s latest value is unresolved (a loaded D row before the settle).
    pub fn is_unknown(&self, seq: u64) -> bool {
        self.raw(seq) == UNKNOWN
    }

    /// Sets (`Some`) or clears (`None`) the code of `seq`'s latest value; either resolves an
    /// unresolved one.
    pub fn set(&mut self, seq: u64, code: Option<u32>) {
        debug_assert!(code.is_none_or(|c| c < UNKNOWN), "a code, not a sentinel");
        self.put(seq, code.unwrap_or(NONE));
    }

    /// Marks `seq`'s latest value unresolved (the index file loader).
    pub fn set_unknown(&mut self, seq: u64) {
        self.put(seq, UNKNOWN);
    }

    fn put(&mut self, seq: u64, new: u32) {
        let (page, i) = Self::slot(seq);
        if new == NONE && !self.pages.contains_key(&page) {
            return;
        }
        let slot = &mut self
            .pages
            .entry(page)
            .or_insert_with(|| vec![NONE; PAGE].into_boxed_slice())[i];
        let known = |c: u32| c != NONE && c != UNKNOWN;
        match (known(*slot), known(new)) {
            (false, true) => self.rows += 1,
            (true, false) => self.rows -= 1,
            _ => {}
        }
        *slot = new;
    }

    /// Rows with a known latest value.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Heap bytes: the pages and the page map (about 32 bytes per entry).
    pub fn heap_bytes(&self) -> usize {
        self.pages.len() * (PAGE * 4 + 32)
    }
}

/// The single writer of one index (commit section once attached; private during the
/// handover). Phase 24b (ADR 0033 decision 2): one writer for every position, with one
/// [`PositionState`] per position and the one root.
pub(crate) struct IndexWriter {
    shared: Arc<IndexShared>,
    stats: std::sync::Arc<IndexStats>,
    /// The table.
    table: TableId,
    /// The next root; `Arc::new(Root::Live(root.clone()))` publishes it (O(1)).
    root: IndexRoot,
    /// Per position, in the definition's order.
    positions: Vec<PositionState>,
    /// **Test only:** panics in a prune install after its first bit removal.
    #[cfg(test)]
    install_panic: bool,
}

/// One position's writer state (Phase 24b): what one index's writer held before, beside the
/// position's part of the root.
pub(crate) struct PositionState {
    /// The position's column slot.
    column: usize,
    codes: ValueCodes,
    latest: LatestValues,
    /// D with the last commit that touched each row.
    dirty_since: BTreeMap<u64, Timestamp>,
    /// Per dirty row, the codes it may have bits for: its value when it became dirty plus every
    /// value put since (bits of a clean row are exactly its latest value).
    dirty_values: BTreeMap<u64, BTreeSet<u32>>,
    /// Bits set in `root.position(0).bitmaps`, maintained by every bit change ([`IndexWriter::set_bit`],
    /// [`IndexWriter::clear_bit`]).
    bits: u64,
    /// The bits the row rules require: per row of D its dirty codes, per other row one if it
    /// has a known latest value; maintained per touched row ([`IndexWriter::touched`]). Debug
    /// builds assert `bits == expected_bits` after every touched row: the global form of the
    /// row rules, cheap for any number of values (code review of item 4, L4).
    expected_bits: u64,
}

/// Sets `seq`'s bit for `v` (a path copy and at most one container if it was absent).
/// Returns the containers copied and whether the bit was absent.
fn insert_bit(bitmaps: &mut PMap<Value, PBitmap>, v: &Value, seq: u64) -> (u64, bool) {
    if bitmaps.get(v).is_some_and(|b| b.contains(seq)) {
        return (0, false);
    }
    let copied = bitmaps.update(v.clone(), |b| match b {
        Some(b) => {
            let before = b.copies().containers;
            b.insert(seq);
            (None, b.copies().containers - before)
        }
        None => {
            let mut b = PBitmap::new();
            b.insert(seq);
            (Some(b), 0)
        }
    });
    (copied, true)
}

/// Clears `seq`'s bit for `v`; an emptied bitmap leaves the map. Returns the containers
/// copied and whether the bit was present.
fn remove_bit(bitmaps: &mut PMap<Value, PBitmap>, v: &Value, seq: u64) -> (u64, bool) {
    if !bitmaps.get(v).is_some_and(|b| b.contains(seq)) {
        return (0, false);
    }
    let (copied, empty) = bitmaps.update(v.clone(), |b| {
        let b = b.expect("present");
        let before = b.copies().containers;
        b.remove(seq);
        (None, (b.copies().containers - before, b.is_empty()))
    });
    if empty {
        bitmaps.remove(v);
    }
    (copied, true)
}

/// Where a prune pass stands: rows up to `after` (in `dirty_by_ts` order) are done; `in_row` is
/// a row whose codes were handled only in part.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PruneCursor {
    after: Option<(Timestamp, u64)>,
    in_row: Option<InRow>,
}

/// An in-row cursor (Phase 11 spec, step 3): the row's `dirty_by_ts` key, its `dirty_since` at
/// its first install in this pass, and the last code handled (`None`: none yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InRow {
    key: (Timestamp, u64),
    since: Timestamp,
    last: Option<u32>,
}

/// Up to `max` rows of `root`'s D last touched at or below `horizon`, from `cursor` on (the
/// in-row cursor's row first), in `(timestamp, sequence)` order.
pub(crate) fn select_batch(
    root: &IndexRoot,
    p: usize,
    horizon: Timestamp,
    cursor: &PruneCursor,
    max: usize,
) -> Vec<(Timestamp, u64)> {
    let lower = match (cursor.in_row, cursor.after) {
        (Some(r), _) => Bound::Included(r.key),
        (None, Some(after)) => Bound::Excluded(after),
        (None, None) => Bound::Unbounded,
    };
    root.position(p)
        .dirty_by_ts
        .range((lower, Bound::Unbounded))
        .map(|(k, ())| *k)
        .take_while(|(ts, _)| *ts <= horizon)
        .take(max)
        .collect()
}

/// What one prune install did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Installed {
    /// Codes handled (≤ the code bound).
    pub codes: usize,
    /// Bitmap containers copied (≤ the container bound, after the first item).
    pub containers: u64,
    /// `PMap` nodes copied.
    pub nodes: u64,
    /// Whether anything changed (a new root must be published).
    pub changed: bool,
    /// Whether a bit was removed or a row left D (the index task's progress).
    pub pruned: bool,
    /// Rows that left D.
    pub rows_cleaned: u64,
}

impl IndexWriter {
    fn new(
        shared: Arc<IndexShared>,
        stats: std::sync::Arc<IndexStats>,
        table: TableId,
        limit: u32,
        lower: Timestamp,
    ) -> Self {
        let positions: Vec<PositionState> = shared
            .def
            .bitmap_positions()
            .iter()
            .map(|position| PositionState {
                column: position.column.index(),
                codes: ValueCodes::new(limit),
                latest: LatestValues::default(),
                dirty_since: BTreeMap::new(),
                dirty_values: BTreeMap::new(),
                bits: 0,
                expected_bits: 0,
            })
            .collect();
        Self {
            shared,
            stats,
            table,
            root: IndexRoot::empty(positions.len(), lower),
            positions,
            #[cfg(test)]
            install_panic: false,
        }
    }

    /// Sets `seq`'s bit for the value of `code`, counting it; returns the containers copied.
    /// A value whose bitmap is absent is inserted as the **interned** value
    /// ([`ValueCodes::value`]), never a caller's copy: a re-added value would otherwise keep a
    /// second `Arc<str>` in the value map that `heap_bytes` does not count (code review of item
    /// 6, L7).
    fn set_bit(&mut self, p: usize, code: u32, seq: u64) -> u64 {
        let (copied, added) = insert_bit(
            &mut position_mut(&mut self.root.positions, p).bitmaps,
            self.positions[p].codes.value(code),
            seq,
        );
        self.positions[p].bits += u64::from(added);
        copied
    }

    /// Clears `seq`'s bit for `v`, counting it; returns the containers copied.
    fn clear_bit(&mut self, p: usize, v: &Value, seq: u64) -> u64 {
        let (copied, removed) = remove_bit(
            &mut position_mut(&mut self.root.positions, p).bitmaps,
            v,
            seq,
        );
        self.positions[p].bits -= u64::from(removed);
        copied
    }

    /// The bits the row rules require of `seq` (see `expected_bits`).
    fn row_expected(&self, p: usize, seq: u64) -> u64 {
        match self.positions[p].dirty_values.get(&seq) {
            Some(codes) => codes.len() as u64,
            None => u64::from(self.positions[p].latest.get(seq).is_some()),
        }
    }

    /// After a change of row `seq` that required `before` bits ([`IndexWriter::row_expected`]
    /// before the change): updates `expected_bits` and runs the debug checks of the row.
    fn touched(&mut self, p: usize, seq: u64, before: u64) {
        self.positions[p].expected_bits =
            self.positions[p].expected_bits + self.row_expected(p, seq) - before;
        self.debug_check_row(p, seq);
    }

    /// The build's row `seq` (Phase 24b: one row read for every position) at `Tb`: an exact
    /// bit per position, not dirty.
    fn load(&mut self, seq: u64, row: &Row) {
        let shared = Arc::clone(&self.shared);
        for p in 0..self.positions.len() {
            let before = self.row_expected(p, seq);
            let code = self.positions[p].codes.intern(&shared.row_code(p, row));
            self.set_bit(p, code, seq);
            self.positions[p].latest.set(seq, Some(code));
            self.positions[p].expected_bits =
                self.positions[p].expected_bits + self.row_expected(p, seq) - before;
        }
        self.root.rows = self.positions[0].latest.rows();
    }

    /// Applies one mutation of a commit at `ts` (Phase 11 spec, "Apply"): the row joins D with
    /// its old value's code, moves to `ts` in the dirty order, and a put sets its bit and adds
    /// the code.
    /// Returns the containers copied. Phase 22: the row is the mutation's after-image
    /// (`Applied::row`; a patch's resolved image).
    ///
    /// Phase 24 (ADR 0031): a mutation that keeps the row's value ([`Self::unchanged`])
    /// changes nothing (not D, not the codes, not `dirty_inserts`).
    ///
    /// Phase 24b (spec "Apply", review round 1 H2): a patch that names none of the index's
    /// columns reads no image and changes nothing; otherwise each position is applied in
    /// turn by [`Self::apply_position`], a position whose column the patch does not name
    /// being skipped with no comparison.
    fn apply_mutation(&mut self, ts: Timestamp, a: &Applied<'_>) -> u64 {
        if let MutationOp::Patch { slots, .. } = &a.mutation.op
            && !(0..self.positions.len()).any(|p| self.patch_names(p, slots))
        {
            return 0;
        }
        (0..self.positions.len())
            .map(|p| self.apply_position(p, ts, a))
            .sum()
    }

    /// [`Self::apply_mutation`] at position `p`: the row joins `D_p` with its old code, moves
    /// to `ts` in `D_p`'s order, and a put sets its bit and adds the code; nothing if the
    /// mutation keeps the position's code ([`Self::unchanged`]). Returns the containers
    /// copied.
    fn apply_position(&mut self, p: usize, ts: Timestamp, a: &Applied<'_>) -> u64 {
        if self.unchanged(p, a) {
            return 0;
        }
        let seq = a.mutation.row_id.sequence;
        let before = self.row_expected(p, seq);
        let mut containers = 0;
        if !self.positions[p].dirty_since.contains_key(&seq) {
            let old: BTreeSet<u32> = self.positions[p].latest.get(seq).into_iter().collect();
            self.positions[p].dirty_values.insert(seq, old);
            let before = self.root.positions[p].dirty.copies().containers;
            position_mut(&mut self.root.positions, p).dirty.insert(seq);
            containers += self.root.positions[p].dirty.copies().containers - before;
            self.shared.dirty_inserts[p].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(previous) = self.positions[p].dirty_since.insert(seq, ts) {
            position_mut(&mut self.root.positions, p)
                .dirty_by_ts
                .remove(&(previous, seq));
        }
        position_mut(&mut self.root.positions, p)
            .dirty_by_ts
            .insert((ts, seq), ());
        match a.row {
            Some(row) => {
                let shared = Arc::clone(&self.shared);
                let code = self.positions[p].codes.intern(&shared.row_code(p, row));
                containers += self.set_bit(p, code, seq);
                self.positions[p]
                    .dirty_values
                    .get_mut(&seq)
                    .expect("a dirty row has a value set")
                    .insert(code);
                self.positions[p].latest.set(seq, Some(code));
            }
            None => self.positions[p].latest.set(seq, None),
        }
        self.root.rows = self.positions[p].latest.rows();
        self.touched(p, seq, before);
        containers
    }

    /// The root to publish; also stores the writer tables' heap estimate beside it
    /// ([`IndexShared::tables_bytes`], O(1)).
    fn live_root(&self) -> Arc<Root<IndexRoot>> {
        self.shared.tables_bytes.store(
            u64::try_from(self.tables_bytes()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        Arc::new(Root::Live(self.root.clone()))
    }

    /// Step 3 of the per-row prune (commit section): handles the codes of the examined batch
    /// rows (`rows`, from `cursor`) against their keep-sets, at most `max_codes` codes and
    /// `max_containers` containers copied (at least one item), and returns the cursor after
    /// it. `horizon` is the pass's `H`, `keeps` the keep-sets at `H` captured at `C`; rows are
    /// interpreted at `H' = max(H, pruned_at)`. Only codes whose bits were removed leave
    /// `dirty_values`; a row leaves D only when all its codes were handled in this pass with
    /// `dirty_since` unchanged, it is settled or reclaimed, and `dirty_since ≤ H'`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install_prune(
        &mut self,
        p: usize,
        horizon: Timestamp,
        rows: &[(Timestamp, u64)],
        keeps: &Keeps,
        cursor: PruneCursor,
        max_codes: usize,
        max_containers: u64,
    ) -> (PruneCursor, Installed) {
        let interpret_at = horizon.max(keeps.pruned_at);
        let stats = std::sync::Arc::clone(&self.stats);
        let mut done = Installed::default();
        let nodes_before = self.node_copies();
        if self.root.lower < interpret_at {
            self.root.lower = interpret_at;
            done.changed = true;
        }
        let mut after = cursor.after;
        let mut resume = cursor
            .in_row
            .filter(|r| rows.first().is_some_and(|k| *k == r.key));
        let (mut kept_for_older, mut items) = (0, 0usize);
        let empty = RetainedValues::default();
        for &key in rows {
            let (_, seq) = key;
            let in_row = resume.take();
            let Some(&since) = self.positions[p].dirty_since.get(&seq) else {
                after = Some(key); // already clean
                continue;
            };
            if since > keeps.captured {
                bump(&stats.prune_rows_skipped, 1); // changed after its keep-set
                after = Some(key);
                continue;
            }
            let keep = match keeps.rows.get(&seq) {
                Some(None) => {
                    after = Some(key); // chain not walked: left as it is
                    continue;
                }
                Some(Some(k)) => k,
                None => &empty, // reclaimed: no value is retained
            };
            let reclaimed = !keeps.rows.contains_key(&seq);
            // The in-row cursor resumes only while the row is unchanged since its first install
            // in this pass ("all codes handled").
            let mut last = match in_row {
                Some(r) if r.since == since => r.last,
                Some(_) => {
                    after = Some(key); // changed since its first install: the next pass
                    continue;
                }
                None => None,
            };
            let before = self.row_expected(p, seq);
            let mut stopped = false;
            loop {
                let next = self.positions[p].dirty_values.get(&seq).and_then(|codes| {
                    let lower = last.map_or(Bound::Unbounded, Bound::Excluded);
                    codes.range((lower, Bound::Unbounded)).next().copied()
                });
                let Some(code) = next else { break };
                if items > 0 && (done.codes >= max_codes || done.containers >= max_containers) {
                    stopped = true;
                    break;
                }
                items += 1;
                done.codes += 1;
                last = Some(code);
                let value = self.positions[p].codes.value(code).clone();
                if keep.values.contains(&value) {
                    if keep.latest.as_ref() != Some(&value) {
                        kept_for_older += 1;
                    }
                    continue;
                }
                done.containers += self.clear_bit(p, &value, seq);
                if let Some(codes) = self.positions[p].dirty_values.get_mut(&seq) {
                    codes.remove(&code);
                }
                bump(&stats.bits_pruned, 1);
                done.changed = true;
                done.pruned = true;
                #[cfg(test)]
                assert!(
                    !self.install_panic,
                    "{}",
                    crate::synchronous::INJECTED_PANIC
                );
            }
            // Codes kept by an earlier install of this pass (the in-row cursor split the row)
            // were judged against an older keep-set: the row is clean only if this keep-set
            // keeps every code still listed (code review of items 6 and 7, finding 1).
            let codes = &self.positions[p].codes;
            let all_kept = self.positions[p]
                .dirty_values
                .get(&seq)
                .is_none_or(|left| left.iter().all(|c| keep.values.contains(codes.value(*c))));
            let clean =
                since <= interpret_at && (reclaimed || keep.settled) && all_kept && !stopped;
            if clean && items > 0 && done.containers >= max_containers {
                stopped = true; // the D removal goes to the next install
            }
            if stopped {
                self.touched(p, seq, before);
                let in_row = InRow { key, since, last };
                return (
                    PruneCursor {
                        after,
                        in_row: Some(in_row),
                    },
                    self.finish(done, nodes_before, kept_for_older),
                );
            }
            if clean {
                items += 1;
                let before = self.root.positions[p].dirty.copies().containers;
                position_mut(&mut self.root.positions, p).dirty.remove(seq);
                done.containers += self.root.positions[p].dirty.copies().containers - before;
                position_mut(&mut self.root.positions, p)
                    .dirty_by_ts
                    .remove(&(since, seq));
                self.positions[p].dirty_since.remove(&seq);
                self.positions[p].dirty_values.remove(&seq);
                bump(&stats.rows_cleaned, 1);
                done.rows_cleaned += 1;
                done.changed = true;
                done.pruned = true;
            }
            self.touched(p, seq, before);
            after = Some(key);
        }
        (
            PruneCursor {
                after,
                in_row: None,
            },
            self.finish(done, nodes_before, kept_for_older),
        )
    }

    fn finish(&self, mut done: Installed, nodes_before: u64, kept_for_older: usize) -> Installed {
        done.nodes = self.node_copies() - nodes_before;
        bump(&self.stats.bits_kept_for_older, kept_for_older);
        if kept_for_older > 0 {
            bump(&self.stats.prune_rounds_kept_for_older, 1);
        }
        done
    }

    /// `PMap` nodes copied so far by the root's maps, over every position (cumulative).
    fn node_copies(&self) -> u64 {
        self.root
            .positions
            .iter()
            .map(|r| r.bitmaps.copies() + r.dirty.copies().nodes + r.dirty_by_ts.copies())
            .sum()
    }

    /// The codes `seq` has a bit for (one pass over the bitmaps: tests and debug checks).
    fn codes_with_bits(&self, p: usize, seq: u64) -> BTreeSet<u32> {
        self.root.positions[p]
            .bitmaps
            .iter()
            .filter(|(_, bits)| bits.contains(seq))
            .map(|(v, _)| {
                self.positions[p]
                    .codes
                    .code_of(v)
                    .expect("a value with bits has a code")
            })
            .collect()
    }

    /// The writer's row rules for `seq` (Phase 14 item 4; Phase 11 writer invariant): a row in
    /// D has exactly the bits of its dirty codes, a row outside D exactly the bit of its latest
    /// value (none if it has none). Debug builds check it for every row an apply, a replay
    /// apply or a prune install touches, bounded per call: the codes' bits when the row has at
    /// most [`ROW_CHECK_VALUES`] codes, and that no other bit is set when also the index holds
    /// at most that many values (the check walks the value map); for any size, the global
    /// count `bits == expected_bits`, which an extra bit of any row breaks. The test helper
    /// [`IndexWriter::check_rules`] checks the full rules for every row.
    fn debug_check_row(&self, p: usize, seq: u64) {
        if !cfg!(debug_assertions) {
            return;
        }
        assert_eq!(
            self.positions[p].bits, self.positions[p].expected_bits,
            "row {seq}: total bits = clean rows with a latest value + Σ |dirty codes|"
        );
        let latest: BTreeSet<u32>;
        let expected = if self.root.positions[p].dirty.contains(seq) {
            self.positions[p]
                .dirty_values
                .get(&seq)
                .expect("a dirty row has a code set")
        } else {
            latest = self.positions[p].latest.get(seq).into_iter().collect();
            &latest
        };
        // Bounded per call: a hot row can hold tens of thousands of codes.
        if expected.len() > ROW_CHECK_VALUES {
            return;
        }
        for code in expected {
            assert!(
                self.root.positions[p]
                    .bitmaps
                    .get(self.positions[p].codes.value(*code))
                    .is_some_and(|b| b.contains(seq)),
                "row {seq}: code {code} has no bit"
            );
        }
        if self.root.positions[p].bitmaps.len() <= ROW_CHECK_VALUES {
            assert_eq!(&self.codes_with_bits(p, seq), expected, "row {seq}: bits");
        }
    }

    /// Phase 24, the dirty-on-change rule (ADR 0031): whether mutation `a` keeps the index as
    /// it is, so the live writer skips it.
    ///
    /// 1. A patch whose slots do not name the column is unchanged, with no image read
    ///    ([`Self::names_column`]; Phase 22's patch rule, which is this rule's image-free
    ///    case).
    /// 2. Otherwise a delete always changes, and a put (a full row, or a patch's resolved
    ///    image) is unchanged only if the row is outside D, its latest value is known, and
    ///    that value's code is the code of the after-image's value (`IndexShared::default` for
    ///    a short row). An insert's row has no latest value, so it always changes.
    ///
    /// Exact because outside D the row's bit is its latest value at every covered snapshot
    /// (ADR 0008 as amended by Phase 7c), and a version with the same value keeps that true
    /// below and above its timestamp; a row in D is applied as before, so the prune's keep-set
    /// rules are unchanged (Invariant 1: index reads stay exact at every covered snapshot). A
    /// skip of the second kind counts one [`IndexShared::unchanged_skips`] (attached writer only). Only the live
    /// writer applies it: [`Self::replay_exact`] uses step 1 only (a loaded writer's D is the
    /// file's, and its unresolved latest values never equal).
    ///
    /// Phase 24b: per position `p` (its code, its D, its counter `unchanged_skips[p]`); a
    /// patch that does not name `p`'s column is unchanged at `p` with nothing counted (review
    /// round 1 H2).
    fn unchanged(&self, p: usize, a: &Applied<'_>) -> bool {
        if !self.names_column(p, a.mutation) {
            return true;
        }
        let seq = a.mutation.row_id.sequence;
        if self.positions[p].dirty_values.contains_key(&seq) {
            return false;
        }
        let (Some(latest), Some(row)) = (self.positions[p].latest.get(seq), a.row) else {
            return false;
        };
        let same = self.positions[p]
            .codes
            .code_of(&self.shared.row_code(p, row))
            == Some(latest);
        // Counted only for the attached writer (review of items 1–2, L5): the handover's
        // private catch-up and attach tail re-apply commits to build a writer, and their skips
        // are not skips of the live index.
        if same && self.shared.rep.lifecycle() == Lifecycle::Attached {
            self.shared.unchanged_skips[p].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        same
    }

    /// Whether a mutation names the indexed column: a put or a delete, or a patch whose slots
    /// hold it (step 1 of [`Self::unchanged`]; Phase 22 exit 6).
    fn names_column(&self, p: usize, m: &nexdb_log::RowMutation) -> bool {
        match &m.op {
            MutationOp::Patch { slots, .. } => self.patch_names(p, slots),
            MutationOp::Put(_) | MutationOp::Delete => true,
        }
    }

    /// Whether a patch's `slots` name position `p`'s column.
    fn patch_names(&self, p: usize, slots: &[(ColumnId, Value)]) -> bool {
        slots
            .iter()
            .any(|(c, _)| c.index() == self.positions[p].column)
    }

    /// The replay-exact apply of one record ([`LoadedIndexWriter::apply_replay`]; only a
    /// loaded, unsettled writer runs it).
    ///
    /// # Errors
    ///
    /// `Unsupported` ("engine limit") when a put would exceed the index's code limit
    /// (`ValueCodes::try_intern`, code review of item 6, L3); the record is then partly
    /// applied, and the caller drops the writer (the index is rebuilt, P3). Phase 22: the
    /// patch rule (step 1 of [`Self::unchanged`], [`Self::names_column`]); a patch naming the
    /// column takes its new value from the record, so it needs no after-image (`images[i]`
    /// may be `None`: a record replayed only for derived components). Phase 24: the rest of
    /// the dirty-on-change rule is not applied here (ADR 0031 decision 3).
    ///
    /// Phase 24b: per position, each first testing whether the mutation names its column
    /// (review round 1 H2: a patch of another column leaves the position untouched).
    fn replay_exact(&mut self, c: &CommitRecord, images: &[Option<Row>]) -> Result<()> {
        debug_assert_eq!(images.len(), c.mutations.len(), "one image per mutation");
        let table = self.table;
        let mut first = true;
        for (m, image) in c
            .mutations
            .iter()
            .zip(images)
            .filter(|(m, _)| m.table == table)
        {
            let mut named = false;
            for p in 0..self.positions.len() {
                if self.names_column(p, m) {
                    named = true;
                    self.replay_position(p, m, image.as_ref())?;
                }
            }
            if named && first {
                injection_point(); // `inject_rep_panic` at a replayed ts (Phase 14 item 6)
                first = false;
            }
        }
        Ok(())
    }

    /// [`Self::replay_exact`] of mutation `m` (which names `p`'s column) at position `p`.
    fn replay_position(
        &mut self,
        p: usize,
        m: &nexdb_log::RowMutation,
        image: Option<&Row>,
    ) -> Result<()> {
        {
            let seq = m.row_id.sequence;
            let before = self.row_expected(p, seq);
            // Phase 24b (M5): the slot's or the image's code (band) at the position.
            let shared = Arc::clone(&self.shared);
            let value = match &m.op {
                MutationOp::Patch { slots, .. } => slots
                    .iter()
                    .find(|(col, _)| col.index() == self.positions[p].column)
                    .map(|(_, v)| shared.code_of(p, v)),
                _ => Applied::new(m, image, None)
                    .row
                    .map(|row| shared.row_code(p, row)),
            };
            let new = match value {
                Some(value) => Some(
                    self.positions[p]
                        .codes
                        .try_intern(&value)
                        .ok_or_else(|| self.code_limit(p, "replay"))?,
                ),
                None => None,
            };
            if let Some(codes) = self.positions[p].dirty_values.get_mut(&seq) {
                if let Some(code) = new {
                    codes.insert(code);
                    self.set_bit(p, code, seq);
                }
            } else {
                let old = self.positions[p].latest.get(seq);
                if let Some(old) = old.filter(|o| Some(*o) != new) {
                    let value = self.positions[p].codes.value(old).clone();
                    self.clear_bit(p, &value, seq);
                }
                if let Some(code) = new {
                    self.set_bit(p, code, seq);
                }
            }
            self.positions[p].latest.set(seq, new);
            self.touched(p, seq, before);
        }
        Ok(())
    }

    /// The error of a replay or settle (`during`) that would exceed the code limit (code
    /// reviews of item 4, L3, and item 6, L3).
    fn code_limit(&self, p: usize, during: &str) -> Error {
        Error::Unsupported {
            message: format!(
                "engine limit: index {} interns at most {} distinct values ({during})",
                self.shared.def.id, self.positions[p].codes.limit
            ),
        }
    }

    /// The end-of-replay settle ([`LoadedIndexWriter::settle`]; only a loaded, unsettled
    /// writer runs it).
    ///
    /// Phase 24b: per position ([`Self::settle_position`]), then the index-wide `lower` and
    /// `rows`; the report sums the positions'.
    fn settle_loaded(
        &mut self,
        authority: &dyn TableReader,
        visible_ts: Timestamp,
        work_batch: usize,
        path: SettlePath,
    ) -> Result<Settled> {
        let mut total = Settled::default();
        for p in 0..self.positions.len() {
            let s = self.settle_position(p, authority, visible_ts, work_batch, path)?;
            total.rows += s.rows;
            total.resolved += s.resolved;
            total.scanned |= s.scanned;
            total.scan_chunks += s.scan_chunks;
        }
        self.root.lower = visible_ts;
        self.root.rows = self.positions[0].latest.rows();
        Ok(total)
    }

    /// [`Self::settle_loaded`] at position `p` (its D, codes and latest values).
    fn settle_position(
        &mut self,
        p: usize,
        authority: &dyn TableReader,
        visible_ts: Timestamp,
        work_batch: usize,
        path: SettlePath,
    ) -> Result<Settled> {
        let unknown: Vec<u64> = self.positions[p]
            .dirty_values
            .keys()
            .copied()
            .filter(|seq| self.positions[p].latest.is_unknown(*seq))
            .collect();
        let limit = work_batch.max(usize::try_from(self.root.rows / 64).unwrap_or(usize::MAX));
        let scanned = match path {
            SettlePath::Auto => unknown.len() > limit,
            SettlePath::Points => false,
            SettlePath::Scan => true,
        } && !unknown.is_empty();
        // Phase 24b (M5): resolved rows take their code (band) at the position.
        let shared = Arc::clone(&self.shared);
        let mut scan_chunks = 0;
        if scanned {
            let mut pending = unknown.iter().copied().peekable();
            let mut cursor = authority.scan(
                visible_ts,
                crate::table::RowIdRange::all(),
                crate::table::Projection::Rows,
                None,
            )?;
            while pending.peek().is_some() {
                let chunk = cursor.next_chunk(work_batch.max(1))?;
                scan_chunks += 1;
                for (id, _, row) in &chunk.fetched.into_rows() {
                    while let Some(seq) = pending.next_if(|s| *s < id.sequence) {
                        self.positions[p].latest.set(seq, None); // not live at visible_ts
                    }
                    if pending.next_if_eq(&id.sequence).is_some() {
                        let code = self.positions[p].codes.try_intern(&shared.row_code(p, row));
                        let code =
                            code.ok_or_else(|| self.code_limit(p, "end-of-replay settle"))?;
                        self.positions[p].latest.set(id.sequence, Some(code));
                    }
                }
                if !chunk.more {
                    break;
                }
            }
            for seq in pending {
                self.positions[p].latest.set(seq, None);
            }
        } else {
            for &seq in &unknown {
                let row = authority.get(visible_ts, RowId::new(seq))?;
                let code = match row {
                    Some(r) => Some(
                        self.positions[p]
                            .codes
                            .try_intern(&shared.row_code(p, &r))
                            .ok_or_else(|| self.code_limit(p, "end-of-replay settle"))?,
                    ),
                    None => None,
                };
                self.positions[p].latest.set(seq, code);
            }
        }
        let settled = self.root.positions[p].dirty.len();
        for (seq, codes) in std::mem::take(&mut self.positions[p].dirty_values) {
            let latest = self.positions[p].latest.get(seq);
            debug_assert!(
                !self.positions[p].latest.is_unknown(seq),
                "row {seq} resolved"
            );
            for code in codes.into_iter().filter(|c| Some(*c) != latest) {
                let value = self.positions[p].codes.value(code).clone();
                self.clear_bit(p, &value, seq);
            }
            if let Some(code) = latest {
                // Present already (superset at the file's point, or set by replay); kept
                // idempotent so that a settled row is exact whatever the file held.
                self.set_bit(p, code, seq);
            }
        }
        position_mut(&mut self.root.positions, p).dirty = PBitmap::new();
        position_mut(&mut self.root.positions, p).dirty_by_ts = PMap::new();
        self.positions[p].dirty_since.clear();
        // D is empty: every row needs exactly the bit of its latest value.
        self.positions[p].expected_bits = self.positions[p].latest.rows();
        debug_assert_eq!(
            self.positions[p].bits, self.positions[p].expected_bits,
            "settled: bits = rows"
        );
        Ok(Settled {
            rows: settled,
            resolved: unknown.len() as u64,
            scanned,
            scan_chunks,
        })
    }

    /// Heap bytes of the writer and its root (estimate, Phase 14 `representation_bytes`):
    /// [`IndexRoot::heap_bytes`] plus [`Self::tables_bytes`]. O(values + chunks).
    #[cfg_attr(any(not(test), loom), allow(dead_code))] // tests
    pub(crate) fn heap_bytes(&self) -> usize {
        self.root.heap_bytes() + self.tables_bytes()
    }

    /// Heap bytes of the writer's own tables (estimate, O(1)): latest-value pages, interned
    /// values, and D's writer maps at about 64 bytes per `dirty_since` entry and 100 per
    /// `dirty_values` entry (its set counted with one code; Phase 14 item 5b: computed at
    /// every publication, so it may not walk D).
    pub(crate) fn tables_bytes(&self) -> usize {
        self.positions
            .iter()
            .map(|p| {
                p.latest.heap_bytes()
                    + p.codes.heap_bytes()
                    + p.dirty_since.len() * 64
                    + p.dirty_values.len() * 100
            })
            .sum()
    }

    /// The root the writer would publish (the checkpoint's index file source).
    #[cfg_attr(any(not(test), loom), allow(dead_code))] // tests
    pub(crate) fn root(&self) -> &IndexRoot {
        &self.root
    }
}

/// An index writer reconstructed from an index file, before its end-of-replay settle (Phase 14
/// item 4, recovery steps 2–4). Its rows of D have no `dirty_since`/`dirty_by_ts` and their
/// latest values may be `UNKNOWN`, so it must not be used like an attached writer: a commit
/// apply would overwrite the loaded dirty codes, a prune never visits the loaded rows of D,
/// and a settle of an attached writer would clear D rows that older snapshots need (code
/// review of item 4, L1). The type allows only the recovery steps: [`Self::apply_replay`]
/// while replaying, then [`Self::settle`], which consumes it and returns the [`IndexWriter`]
/// that recovery attaches. It does not implement [`SyncWriter`] (no publish, attach, commit
/// apply or prune install), and an [`IndexWriter`] has no replay-exact apply or settle.
pub(crate) struct LoadedIndexWriter {
    writer: IndexWriter,
}

#[cfg_attr(any(not(test), loom), allow(dead_code))] // `apply_replay`, `heap_bytes`, `root`: tests
impl LoadedIndexWriter {
    /// A writer reconstructed from a decoded index file (Phase 14, "Index file", load): codes
    /// interned in value order, the bitmaps and D taken over, then the **inversion**: a row
    /// outside D with a bit gets that code as its latest value (rule X9: at most one), a row
    /// in D gets every code it has a bit for as its dirty codes and an unresolved (`UNKNOWN`)
    /// latest value; `dirty_since` and `dirty_by_ts` stay empty (nothing reads them before the
    /// settle). Rule X10 is checked against the file's `rows`, which the root keeps until the
    /// settle. Phase 14 invariant P1: the result answers every snapshot at the entry's
    /// `replay_from` as the original did.
    ///
    /// # Errors
    ///
    /// The violated rule (X6, X9, X10), for the caller to name the file.
    pub(crate) fn from_loaded(
        shared: Arc<IndexShared>,
        stats: std::sync::Arc<IndexStats>,
        limit: u32,
        loaded: crate::index_file::LoadedIndex,
    ) -> std::result::Result<Self, String> {
        let crate::index_file::LoadedIndex {
            header,
            lower,
            rows,
            positions,
        } = loaded;
        let mut w = IndexWriter::new(shared, stats, header.table, limit, lower);
        if positions.len() != w.positions.len() {
            return Err(format!(
                "X11: {} positions, the index has {}",
                positions.len(),
                w.positions.len()
            ));
        }
        // Phase 24b: the inversion per position (X6, X9, X10 per position).
        for (p, crate::index_file::LoadedPosition { values, dirty }) in
            positions.into_iter().enumerate()
        {
            if values.len() > w.positions[p].codes.limit as usize {
                return Err(format!(
                    "X6: position {p}: {} values above the code limit {}",
                    values.len(),
                    w.positions[p].codes.limit
                ));
            }
            let mut clean_with_bit = 0_u64;
            for (value, bitmap) in values {
                let code = w.positions[p].codes.intern(&value);
                for seq in bitmap.iter() {
                    if dirty.contains(seq) {
                        w.positions[p]
                            .dirty_values
                            .entry(seq)
                            .or_default()
                            .insert(code);
                    } else if let Some(other) = w.positions[p].latest.get(seq) {
                        return Err(format!(
                            "X9: position {p}: clean row {seq} has bits for {:?} and {value:?}",
                            w.positions[p].codes.value(other)
                        ));
                    } else {
                        w.positions[p].latest.set(seq, Some(code));
                        clean_with_bit += 1;
                    }
                }
                w.positions[p].bits += bitmap.len();
                position_mut(&mut w.root.positions, p)
                    .bitmaps
                    .insert(value, bitmap);
            }
            for seq in dirty.iter() {
                w.positions[p].dirty_values.entry(seq).or_default();
                w.positions[p].latest.set_unknown(seq);
            }
            if rows < clean_with_bit || rows > clean_with_bit + dirty.len() {
                return Err(format!(
                    "X10: position {p}: rows {rows} outside [{clean_with_bit}, {clean_with_bit} + |D| {}]",
                    dirty.len()
                ));
            }
            // Every bit is a clean row's latest value or one of its D row's dirty codes.
            w.positions[p].expected_bits = clean_with_bit
                + w.positions[p]
                    .dirty_values
                    .values()
                    .map(|codes| codes.len() as u64)
                    .sum::<u64>();
            debug_assert_eq!(
                w.positions[p].bits, w.positions[p].expected_bits,
                "the inversion accounts for every bit"
            );
            position_mut(&mut w.root.positions, p).dirty = dirty;
        }
        // X10 across the positions (code review of item 6): every position holds the same live
        // rows, so a row clean with a bit at one position (live) has a bit or is in D at every
        // other. Set operations on whole containers: O(chunks), not O(rows).
        if w.root.positions.len() > 1 {
            use crate::pbitmap::Candidates;
            let mut clean_somewhere = Candidates::new();
            let mut covered: Vec<Candidates> = Vec::with_capacity(w.root.positions.len());
            for p in 0..w.root.positions.len() {
                let position = w.root.position(p);
                let with_bit = Candidates::or_of(position.bitmaps.iter().map(|(_, b)| b));
                let dirty = Candidates::or_of([&position.dirty]);
                clean_somewhere = clean_somewhere.or(&with_bit.and_not(&dirty));
                covered.push(with_bit.or(&dirty));
            }
            for (q, covered) in covered.iter().enumerate() {
                if let Some(seq) = clean_somewhere.and_not(covered).iter().next() {
                    return Err(format!(
                        "X10: position {q}: row {seq}, clean with a bit at another position, \
                         has no bit and is not in D"
                    ));
                }
            }
        }
        w.root.rows = rows;
        Ok(Self { writer: w })
    }

    /// Replay-exact apply of one record (Phase 14 recovery step 3; no snapshot below the
    /// recovered `visible_ts` exists, so nothing needs the old bits): for a row outside D, a
    /// put of `v` removes the bit of its latest value (if any and not `v`), sets `v`'s bit and
    /// `latest = v`, a delete removes the latest bit and clears `latest`; a row in D (loaded
    /// dirty) gets the bit and the dirty code added and its latest value set (resolved),
    /// without `dirty_since`/`dirty_by_ts`. No row enters D. `rows` and `lower` are left to the
    /// settle. Calls the `inject_rep_panic` hook after the first mutation, as the commit-path
    /// apply does.
    ///
    /// # Errors
    ///
    /// `Unsupported` ("engine limit") at the code limit (`ValueCodes::try_intern`; code review
    /// of item 6, L3: no panic); the writer must then be dropped (recovery rebuilds the index,
    /// reason "replay error"). Other panics (engine bugs, the `inject_rep_panic` hook) are
    /// caught by recovery's `catch_unwind` (reason "replay panic").
    pub(crate) fn apply_replay(&mut self, record: &Record) -> Result<()> {
        match record {
            Record::Commit(c) => self.writer.replay_exact(c, &vec![None; c.mutations.len()]),
            Record::Catalog(_) => Ok(()),
        }
    }

    /// [`Self::apply_replay`] of a commit record (recovery's replay target receives commit
    /// records, Phase 14 recovery step 3).
    ///
    /// # Errors
    ///
    /// As [`Self::apply_replay`].
    pub(crate) fn apply_replay_commit(
        &mut self,
        record: &CommitRecord,
        images: &[Option<Row>],
    ) -> Result<()> {
        self.writer.replay_exact(record, images)
    }

    /// The end-of-replay step of a loaded index (Phase 14 recovery step 4, decision 9): the
    /// rows of D whose latest value replay did not resolve are read from `authority` at
    /// `visible_ts` (which must cover it: authorities end replay first) — by `get` in ascending
    /// `RowId` order when they are at most `max(work_batch, rows / 64)` (`rows` = the root's,
    /// the file's value), otherwise by one ordered `scan_chunk` pass (chunks of `work_batch`)
    /// merged with them; `path` forces either for tests. Then every row of D keeps only its
    /// latest value's bit, D and the dirty maps are cleared, `lower = visible_ts`, and `rows`
    /// and `root.rows` are recomputed from `latest`. The returned writer holds exactly the state
    /// a fresh build at `visible_ts` holds (bits exact, D empty), so it may be attached.
    ///
    /// # Errors
    ///
    /// An authority read error, or `Unsupported` ("engine limit") when a value read would
    /// exceed the index's code limit (no panic, L3); the writer is dropped and the caller
    /// rebuilds the index (P3).
    pub(crate) fn settle(
        mut self,
        authority: &dyn TableReader,
        visible_ts: Timestamp,
        work_batch: usize,
        path: SettlePath,
    ) -> Result<(IndexWriter, Settled)> {
        let settled = self
            .writer
            .settle_loaded(authority, visible_ts, work_batch, path)?;
        Ok((self.writer, settled))
    }

    /// Heap bytes ([`IndexWriter::heap_bytes`]).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.writer.heap_bytes()
    }

    /// The loaded root (the file's, plus replayed bits).
    pub(crate) fn root(&self) -> &IndexRoot {
        self.writer.root()
    }
}

#[cfg(all(test, not(loom)))]
impl LoadedIndexWriter {
    /// [`IndexWriter::image`].
    pub(crate) fn image(&self, upto: u64) -> WriterImage {
        self.writer.image(upto)
    }

    /// [`IndexWriter::check_rules`].
    pub(crate) fn check_rules(&self, upto: u64) {
        self.writer.check_rules(upto);
    }

    /// [`IndexWriter::image_at`].
    pub(crate) fn writer_image_at(&self, p: usize, upto: u64) -> WriterImage {
        self.writer.image_at(p, upto)
    }

    /// Lowers the code limit (L3 tests: the settle's first new value exceeds it).
    pub(crate) fn set_code_limit(&mut self, limit: u32) {
        for p in &mut self.writer.positions {
            p.codes.limit = limit;
        }
    }
}

/// A writer's state by value, comparable across writers whose codes differ (tests, and the
/// crash loop's loaded-equals-fresh-build check, Phase 24b item 6).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(feature = "testing")]
pub(crate) struct WriterImage {
    /// Value → row sequences with its bit.
    pub bitmaps: BTreeMap<Value, Vec<u64>>,
    /// D.
    pub dirty: Vec<u64>,
    /// Per row of D, the values of its dirty codes.
    pub dirty_values: BTreeMap<u64, BTreeSet<Value>>,
    /// Rows with a known latest value.
    pub latest: BTreeMap<u64, Value>,
    /// Rows whose latest value is unresolved.
    pub unknown: Vec<u64>,
    /// The root's `lower` and `rows`.
    pub lower: Timestamp,
    /// The root's row count.
    pub rows: u64,
}

#[cfg(all(test, not(loom)))]
impl IndexWriter {
    /// The writer's state by value at position 0, for rows below `upto`.
    pub(crate) fn image(&self, upto: u64) -> WriterImage {
        self.image_at(0, upto)
    }
}

impl IndexWriter {
    /// The writer's state by value at position `p` (Phase 24b), for rows below `upto`.
    #[cfg(feature = "testing")]
    pub(crate) fn image_at(&self, p: usize, upto: u64) -> WriterImage {
        WriterImage {
            bitmaps: self
                .root
                .position(p)
                .bitmaps
                .iter()
                .map(|(v, b)| (v.clone(), b.iter().collect()))
                .collect(),
            dirty: self.root.positions[p].dirty.iter().collect(),
            dirty_values: self.positions[p]
                .dirty_values
                .iter()
                .map(|(seq, codes)| {
                    let values = codes
                        .iter()
                        .map(|c| self.positions[p].codes.value(*c).clone());
                    (*seq, values.collect())
                })
                .collect(),
            latest: (0..upto)
                .filter_map(|seq| {
                    Some((
                        seq,
                        self.positions[p]
                            .codes
                            .value(self.positions[p].latest.get(seq)?)
                            .clone(),
                    ))
                })
                .collect(),
            unknown: (0..upto)
                .filter(|s| self.positions[p].latest.is_unknown(*s))
                .collect(),
            lower: self.root.lower,
            rows: self.root.rows,
        }
    }
}

#[cfg(all(test, not(loom)))]
impl IndexWriter {
    /// The writer's row rules (`debug_check_row`, the full form) for every row below `upto`,
    /// plus: D = `dirty_values`' keys, `dirty_since` empty or equal to D, a dirty row's known
    /// latest value among its codes, no unresolved latest value outside D.
    pub(crate) fn check_rules(&self, upto: u64) {
        for p in 0..self.positions.len() {
            self.check_rules_at(p, upto);
        }
    }

    /// [`Self::check_rules`] at position `p` (Phase 24b).
    pub(crate) fn check_rules_at(&self, p: usize, upto: u64) {
        // Every value-map key is the interned value: one string per value (code review of
        // item 6, L7).
        for (v, _) in self.root.positions[p].bitmaps.iter() {
            let code = self.positions[p]
                .codes
                .code_of(v)
                .expect("a value with bits is interned");
            let interned = self.positions[p].codes.value(code);
            let text = |v: &Value| match v {
                Value::Text(s) => Some(s.as_ptr()),
                Value::Json(j) => Some(j.as_str().as_ptr()),
                _ => None,
            };
            assert_eq!(
                text(v),
                text(interned),
                "{v:?}: the key is the interned string"
            );
        }
        let dirty: Vec<u64> = self.root.positions[p].dirty.iter().collect();
        assert_eq!(
            dirty,
            self.positions[p]
                .dirty_values
                .keys()
                .copied()
                .collect::<Vec<_>>()
        );
        assert!(
            self.positions[p].dirty_since.is_empty()
                || dirty
                    == self.positions[p]
                        .dirty_since
                        .keys()
                        .copied()
                        .collect::<Vec<_>>(),
            "dirty_since"
        );
        for seq in 0..upto {
            let bits = self.codes_with_bits(p, seq);
            match self.positions[p].dirty_values.get(&seq) {
                Some(codes) => {
                    assert_eq!(&bits, codes, "row {seq} of D: bits = dirty codes");
                    if let Some(code) = self.positions[p].latest.get(seq) {
                        assert!(codes.contains(&code), "row {seq}: latest not in codes");
                    }
                }
                None => {
                    assert!(
                        !self.positions[p].latest.is_unknown(seq),
                        "row {seq} unresolved outside D"
                    );
                    let latest: BTreeSet<u32> =
                        self.positions[p].latest.get(seq).into_iter().collect();
                    assert_eq!(bits, latest, "clean row {seq}: bits = latest value");
                }
            }
        }
    }
}

/// The root a fresh build at `lower` holds for `rows` (`RowId.sequence` and the indexed value
/// of every live row): exact bits, D empty (test fixtures and oracles).
#[cfg(all(test, not(loom)))]
pub(crate) fn exact_root<'a>(
    lower: Timestamp,
    rows: impl IntoIterator<Item = (u64, &'a Value)>,
) -> IndexRoot {
    exact_root_codes(
        lower,
        1,
        rows.into_iter().map(|(seq, v)| (seq, vec![v.clone()])),
    )
}

/// [`exact_root`] of `positions` positions (Phase 24b): `rows` gives each live row's code at
/// every position (test fixtures and oracles).
#[cfg(feature = "testing")]
pub(crate) fn exact_root_codes(
    lower: Timestamp,
    positions: usize,
    rows: impl IntoIterator<Item = (u64, Vec<Value>)>,
) -> IndexRoot {
    let mut root = IndexRoot::empty(positions, lower);
    for (seq, codes) in rows {
        debug_assert_eq!(codes.len(), positions, "one code per position");
        for (p, code) in codes.iter().enumerate() {
            insert_bit(&mut position_mut(&mut root.positions, p).bitmaps, code, seq);
        }
        root.rows += 1;
    }
    root
}

/// Most values an index may hold for [`IndexWriter::debug_check_row`] to also check that a
/// row has no bit beyond its codes (the check walks the value map).
const ROW_CHECK_VALUES: usize = 256;

/// How [`IndexWriter::settle`] resolves unresolved latest values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettlePath {
    /// Point reads up to `max(work_batch, rows / 64)` rows, else one ordered scan.
    Auto,
    /// Point reads (tests).
    #[cfg_attr(any(not(test), loom), allow(dead_code))]
    Points,
    /// One ordered scan (tests).
    #[cfg_attr(any(not(test), loom), allow(dead_code))]
    Scan,
}

/// What [`IndexWriter::settle`] did (`RecoveryReport::settle_rows`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Settled {
    /// Rows of the loaded D settled.
    pub rows: u64,
    /// Of them, rows whose latest value was read from the authority.
    pub resolved: u64,
    /// Whether the ordered-scan path ran.
    pub scanned: bool,
    /// `scan_chunk` calls of the ordered-scan path (0 for point reads).
    pub scan_chunks: u64,
}

impl SyncWriter for IndexWriter {
    fn rep(&self) -> RepId {
        RepId::Index(self.shared.def.id)
    }

    fn control(&self) -> &RepControl {
        self.shared.rep.control()
    }

    fn touches(&self, record: &Record) -> bool {
        match record {
            Record::Commit(c) => c.mutations.iter().any(|m| m.table == self.table),
            Record::Catalog(_) => false,
        }
    }

    fn apply_private(&mut self, record: &Record, images: &[Option<Row>]) {
        let Record::Commit(c) = record else {
            return;
        };
        debug_assert_eq!(images.len(), c.mutations.len(), "one image per mutation");
        let ts = c.commit_ts;
        let mut first = true;
        let table = self.table;
        let nodes = self.node_copies();
        let mut containers = 0;
        for (m, image) in c
            .mutations
            .iter()
            .zip(images)
            .filter(|(m, _)| m.table == table)
        {
            containers += self.apply_mutation(ts, &Applied::new(m, image.as_ref(), None));
            if first {
                injection_point(); // after the first path copy (`inject_rep_panic`)
                first = false;
            }
        }
        bump(&self.stats.apply_commits, 1);
        bump(
            &self.stats.apply_nodes,
            usize::try_from(self.node_copies() - nodes).unwrap_or(usize::MAX),
        );
        bump(
            &self.stats.apply_containers,
            usize::try_from(containers).unwrap_or(usize::MAX),
        );
    }

    fn publish(&mut self, locks: &LockStats, retired: &mut Retired) {
        retired.push(self.shared.rep.root.swap(locks, self.live_root()));
    }

    fn disconnect(&self, locks: &LockStats, retired: &mut Retired) {
        bump(&self.stats.disconnects, 1);
        bump(&self.stats.resets, 1);
        retired.push(self.shared.rep.disconnect(locks));
    }

    fn attach(&mut self, locks: &LockStats, retired: &mut Retired, applied: Timestamp) {
        retired.push(self.shared.rep.attach(locks, self.live_root(), applied));
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn persists(&self) -> bool {
        true
    }

    /// The root as `publish` last published it (persistent maps: an O(1) clone).
    fn persist_root(&self) -> Option<crate::persist::RepRoot> {
        Some(crate::persist::RepRoot::Index(std::sync::Arc::new(
            self.root.clone(),
        )))
    }
}

/// The handover build of an index: bitmaps and the latest-value table from the authority at
/// `Tb`, read in chunks; D empty.
pub(crate) struct IndexBuild {
    shared: Arc<IndexShared>,
    stats: std::sync::Arc<IndexStats>,
    limit: u32,
}

#[cfg(all(test, not(loom)))]
impl IndexBuild {
    /// The handover build of index `i` of `e` (tests: a fresh build to compare with).
    pub(crate) fn for_tests(e: &EngineInner, i: IndexId) -> Self {
        Self {
            shared: e.index_state(i).expect("an index"),
            stats: e.index_stats.clone(),
            limit: u32::MAX - 1,
        }
    }
}

impl SyncBuild for IndexBuild {
    fn rep(&self) -> RepId {
        RepId::Index(self.shared.def.id)
    }

    fn control(&self) -> &RepControl {
        self.shared.rep.control()
    }

    fn build(&self, engine: &EngineInner, tb: Timestamp) -> Result<Box<dyn SyncWriter>> {
        let def = &self.shared.def;
        let authority = engine
            .table(def.table)
            .expect("indexed table exists")
            .reader
            .clone();
        let mut writer = IndexWriter::new(
            self.shared.clone(),
            self.stats.clone(),
            def.table,
            self.limit,
            tb,
        );
        // Phase 14 item 1: rows stream into the writer chunk by chunk (the transient heap is
        // one chunk; no collected row set).
        engine.debug_assert_readable(tb);
        let mut cursor = authority.scan(
            tb,
            crate::table::RowIdRange::all(),
            crate::table::Projection::Rows,
            None,
        )?;
        loop {
            let chunk = cursor.next_chunk(engine.work_batch())?;
            for (id, _, row) in &chunk.fetched.into_rows() {
                // Phase 24b: one row read for every position (M5: their codes or bands).
                writer.load(id.sequence, row);
                bump(&self.stats.build_rows_read, 1);
            }
            if !chunk.more {
                break;
            }
        }
        bump(&self.stats.builds, 1);
        Ok(Box::new(writer))
    }
}

impl EngineInner {
    /// **Test support** (Phase 24b item 6, the crash loop): the attached writer of bitmap
    /// index `i` equals a fresh build of its table at `visible_ts`: the same number of
    /// positions, and at each its whole image except `lower` (bitmaps, D, the dirty rows'
    /// values, latest and unresolved codes by value, the root's row count) and its bit
    /// counters. Call it with no commit in flight (the build reads the table at `visible_ts`
    /// before the comparison takes the commit section; a commit between them is reported as a
    /// moved `visible_ts`), and only where D is exact: with no commit since the recovery (or
    /// the last full prune), since a commit's D keeps rows a fresh build has clean.
    ///
    /// # Errors
    ///
    /// What differs, the build's errors, or an index that is not attached.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn check_bitmap_index_fresh(&self, i: IndexId) -> std::result::Result<(), String> {
        let shared = self.index_state(i).ok_or("no such index")?;
        let ts = self.visible_ts();
        let mut fresh = IndexBuild {
            shared,
            stats: std::sync::Arc::default(),
            limit: self.config.test_max_index_codes(),
        }
        .build(self, ts)
        .map_err(|e| format!("fresh build: {e}"))?;
        let fresh: &mut IndexWriter = fresh
            .as_any_mut()
            .downcast_mut()
            .ok_or("an index build is an index writer")?;
        let mut guard = self.commit_section().ok_or("poisoned")?;
        if self.visible_ts() != ts {
            return Err(format!("visible_ts moved from {ts} during the check"));
        }
        let writer = guard
            .sync
            .get_mut(RepId::Index(i))
            .and_then(|w| w.as_any_mut().downcast_mut::<IndexWriter>())
            .ok_or("the index is not attached")?;
        let upto = writer
            .positions
            .iter()
            .chain(&fresh.positions)
            .flat_map(|p| p.latest.pages.keys().copied())
            .max()
            .map_or(0, |page| (page + 1) * PAGE as u64);
        if writer.positions.len() != fresh.positions.len()
            || writer.root.positions.len() != fresh.root.positions.len()
        {
            return Err(format!(
                "index {i}: the writer has {} positions, a fresh build {}",
                writer.positions.len(),
                fresh.positions.len()
            ));
        }
        for p in 0..fresh.positions.len() {
            let (mut got, mut want) = (writer.image_at(p, upto), fresh.image_at(p, upto));
            // `lower` is the only part that may differ: the build covers from `ts`.
            (got.lower, want.lower) = (Timestamp::default(), Timestamp::default());
            let counters = |w: &IndexWriter| (w.positions[p].bits, w.positions[p].expected_bits);
            if got != want || counters(writer) != counters(fresh) {
                return Err(format!(
                    "index {i} position {p} at {ts}: the writer {got:?} (bits {:?}) differs \
                     from a fresh build {want:?} (bits {:?})",
                    counters(writer),
                    counters(fresh)
                ));
            }
        }
        Ok(())
    }
}

/// The index map: a leaf lock; callers clone the `Arc`s they need and release it.
pub(crate) type Indexes = RwLock<BTreeMap<IndexId, Arc<IndexShared>>>;

impl EngineInner {
    /// One task step of an index (the caller holds its maintenance mutex): the handover while
    /// not attached; once attached, a per-row prune pass of each position whose D is large
    /// (`|D_p| > max(4 096, rows / 8)`, Phase 24b) at the version horizon GC last pruned the
    /// authorities at, loaded fresh
    /// (Phase 11 spec, "Per-row prune at `H`"). Returns whether it made progress (a prune
    /// that removed nothing, e.g. while the horizon is held, is no progress).
    pub(crate) fn maintain_index(&self, shared: &Arc<IndexShared>) -> bool {
        let build = IndexBuild {
            shared: shared.clone(),
            stats: self.index_stats.clone(),
            limit: self.config.test_max_index_codes(),
        };
        if self.handover_step(&build) == crate::Step::Progress {
            return true;
        }
        if shared.rep.lifecycle() != Lifecycle::Attached {
            return false;
        }
        // Phase 24b: the size trigger is per position (`|D_p| > max(4 096, rows / 8)`), and
        // only the large positions are pruned.
        let large: Vec<usize> = {
            let root = shared.rep.root.load(&self.locks);
            match &*root {
                Root::Live(r) => (0..r.positions.len())
                    .filter(|p| r.position(*p).dirty.len() > PRUNE_TRIGGER_MIN.max(r.rows / 8))
                    .collect(),
                Root::Empty => Vec::new(),
            }
        };
        if large.is_empty() {
            return false;
        }
        bump(&self.index_stats.size_prunes, 1);
        let horizon = Timestamp::new(self.version_horizon.load(Ordering::Acquire));
        let mut pruned = false;
        for p in large {
            pruned |= self.prune_position(shared, p, horizon, &mut std::thread::yield_now);
        }
        pruned
    }

    /// GC's index step (Phase 11 spec, "GC"): a per-row prune pass at `horizon` over every
    /// attached index whose maintenance mutex is free (`try_lock`; a busy index is skipped),
    /// yielding between installs.
    pub(crate) fn prune_indexes(&self, horizon: Timestamp) {
        for shared in self.index_states() {
            let Some(mutex) = self.rep_mutex(RepId::Index(shared.def.id)) else {
                continue;
            };
            let _guard = match mutex.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    bump(&self.index_stats.prunes_busy, 1);
                    continue;
                }
            };
            self.prune_index(&shared, horizon, &mut std::thread::yield_now);
        }
    }

    /// One per-row prune pass of `shared` at `horizon` (RFC 8.4 rule; the caller holds the
    /// index's maintenance mutex). Per install: (1) a batch of at most `work_batch` dirty rows
    /// last touched at or below `horizon`, from a root (no lock); (2) their keep-sets at
    /// `horizon` (one authority hold of at most `work_batch` versions); (3) the install under
    /// the commit section, which stops if the index was rebuilt or disconnected; then
    /// `between` runs (GC yields). Returns whether it removed a bit or a row left D.
    ///
    /// Phase 24b: one pass per position, in order ([`Self::prune_position`]); returns whether
    /// any pruned.
    pub(crate) fn prune_index(
        &self,
        shared: &IndexShared,
        horizon: Timestamp,
        between: &mut dyn FnMut(),
    ) -> bool {
        let mut pruned = false;
        for p in 0..shared.positions.len() {
            pruned |= self.prune_position(shared, p, horizon, between);
        }
        pruned
    }

    /// One per-row prune pass of position `p` of `shared` at `horizon` (Phase 24b spec,
    /// "Prune"): the batch from `D_p`'s order, keep-sets mapped to `p`'s codes (bands), and
    /// installs of `p` only into the one root, each raising the index-wide `lower` (which only
    /// narrows coverage: the other positions stay supersets above it). Two positions'
    /// installs never interleave within one install; the cursor is this pass's, of `p`.
    pub(crate) fn prune_position(
        &self,
        shared: &IndexShared,
        p: usize,
        horizon: Timestamp,
        between: &mut dyn FnMut(),
    ) -> bool {
        let rep = RepId::Index(shared.def.id);
        let epoch = shared.rep.epoch();
        if shared.rep.lifecycle() != Lifecycle::Attached {
            return false;
        }
        let Some(authority) = self.table(shared.def.table) else {
            return false;
        };
        let mut pruned = false;
        let max = self.work_batch();
        let mut cursor = PruneCursor::default();
        // A prune install in progress, from the first install to the pass's end (latency
        // windows).
        let mut episode = None;
        loop {
            // 1. The batch, from a root.
            let batch = {
                let root = shared.rep.root.load(&self.locks);
                let Root::Live(root) = &*root else {
                    return pruned;
                };
                select_batch(root, p, horizon, &cursor, max)
            };
            if batch.is_empty() {
                return pruned;
            }
            let seqs: Vec<u64> = batch.iter().map(|(_, seq)| *seq).collect();
            #[cfg(feature = "testing")]
            if let Some(hook) = shared
                .prune_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
            {
                hook(self, &seqs);
            }
            // 2. Keep-sets (at most `work_batch` versions walked: possibly only a prefix).
            // A read error ends the pass (Phase 13b spec, "Fallible reads and errors"): nothing
            // of this batch was installed; the next pass selects it again.
            let Ok(keeps) = row_keeps_bounded(&*authority.gc, shared, p, horizon, &seqs, max)
            else {
                bump(&self.index_stats.prune_read_errors, 1);
                return pruned;
            };
            debug_assert!(keeps.examined >= 1, "a non-empty batch makes progress");
            let rows = &batch[..keeps.examined.clamp(1, batch.len())];
            // 3. The install.
            if episode.is_none() {
                episode = Some(Episode::start(&self.sync_stats));
            }
            // Maintenance priority (code review of items 6 and 7, finding 2).
            let Some(mut guard) = self.maintenance_section() else {
                return pruned; // poisoned
            };
            let section = &mut *guard;
            let mut retired = section.sync.take_retired();
            // A panic in the install (an engine bug) disconnects the index, as a failed apply
            // does, instead of unwinding into the commit section, which would poison the
            // engine (ADR 0016: only an authority failure poisons).
            let installed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let writer = (shared.rep.epoch() == epoch)
                    .then(|| section.sync.get_mut(rep))
                    .flatten()
                    .and_then(|w| w.as_any_mut().downcast_mut::<IndexWriter>())?;
                let (next, done) = writer.install_prune(
                    p,
                    horizon,
                    rows,
                    &keeps,
                    cursor,
                    max,
                    PRUNE_INSTALL_CONTAINERS,
                );
                if done.changed {
                    writer.publish(&self.locks, &mut retired);
                }
                Some((next, done))
            }));
            let (next, done) = match installed {
                Ok(Some(installed)) => installed,
                Ok(None) => {
                    section.sync.retired = retired;
                    bump(&self.index_stats.prunes_skipped, 1);
                    return pruned; // rebuilt or disconnected meanwhile: the rebuild starts clean
                }
                Err(_) => {
                    if let Some(writer) = section.sync.get_mut(rep) {
                        writer.disconnect(&self.locks, &mut retired);
                    }
                    section.sync.retired = retired;
                    section.sync.retire(rep);
                    self.sync_stats
                        .disconnects
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return pruned;
                }
            };
            section.sync.retired = retired;
            pruned |= done.pruned;
            self.sync_stats
                .record_prune_install(done.codes, done.containers, done.nodes);
            shared.prune_installs[p].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            shared.rows_cleaned[p]
                .fetch_add(done.rows_cleaned, std::sync::atomic::Ordering::Relaxed);
            drop(guard); // retired roots are dropped here, outside the commit mutex
            cursor = next;
            between();
        }
    }

    /// Resets an index (a rebuild request, commit section); its task rebuilds it through the
    /// handover.
    pub(crate) fn request_rebuild(&self, i: IndexId) {
        if let Some(shared) = self.index_state(i) {
            if shared.rep.lifecycle() == Lifecycle::Attached {
                bump(&self.index_stats.resets, 1);
            }
            if self
                .request_sync_rebuild(RepId::Index(i), &shared.rep)
                .is_ok()
            {
                bump(&self.index_stats.rebuilds, 1);
            }
        }
    }

    /// **Test only:** sets a hook that runs in every prune install step of index `i` between
    /// the batch selection and the keep-set capture, with the batch's row sequences, holding
    /// the index's maintenance mutex (and, from GC, the GC mutex) but not the commit mutex:
    /// the hook may commit (deterministic interleavings of the RFC 8.4 per-row rule).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_index_prune_hook(&self, i: IndexId, hook: Option<PruneHook>) {
        if let Some(shared) = self.index_state(i) {
            *shared
                .prune_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
        }
    }

    pub(crate) fn index_states(&self) -> Vec<Arc<IndexShared>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.indexes).values().cloned().collect()
    }

    pub(crate) fn index_state(&self, i: IndexId) -> Option<Arc<IndexShared>> {
        // The map lock is not an ADR 0019 subject: untimed.
        read(&self.indexes).get(&i).cloned()
    }
}

/// Counts rows per code of `position` (its value or band, Phase 24b), in code order (zero
/// counts never appear).
fn facets(rows: &[(RowId, Row)], position: &nexdb_core::BitmapColumn) -> Vec<(Value, usize)> {
    let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
    for (_, row) in rows {
        let value = &row.values()[position.column.index()]; // slot: conformed or own rows
        *counts.entry(position.code_of(value)).or_default() += 1;
    }
    counts.into_iter().collect()
}

/// The first of `wanted` (ascending) missing from `found` (ascending, a subsequence).
fn first_missing(wanted: &[RowId], found: impl Iterator<Item = RowId>) -> Option<RowId> {
    let mut found = found.peekable();
    for id in wanted {
        if found.next_if_eq(id).is_none() {
            return Some(*id);
        }
    }
    None
}

/// Two-way merge of committed and own rows by `RowId` (they never share an id).
fn merge_by_id(
    committed: Vec<(RowId, Row)>,
    own: impl Iterator<Item = (RowId, Row)>,
) -> Vec<(RowId, Row)> {
    let mut own = own.peekable();
    let mut out = Vec::with_capacity(committed.len());
    for (id, row) in committed {
        while let Some(o) = own.next_if(|(o, _)| *o < id) {
            out.push(o);
        }
        out.push((id, row));
    }
    out.extend(own);
    out
}

/// Merges own rows (their values pushed) into a committed batch by `RowId`.
pub(crate) fn merge_batch(
    committed: Batch,
    own: &[(RowId, &Row)],
    table: &nexdb_core::TableDef,
    columns: &[ColumnId],
) -> Batch {
    if own.is_empty() {
        return committed;
    }
    let n = committed.len() + own.len();
    // Dictionary columns stay dictionary columns, so committed codes are copied.
    let mut out: Vec<nexdb_core::Column> = columns
        .iter()
        .zip(&committed.columns)
        .map(|(c, src)| match src.data() {
            nexdb_core::ColumnVec::Dict(d) => nexdb_core::Column::typed(
                nexdb_core::DataType::Text,
                nexdb_core::ColumnVec::Dict(nexdb_core::Dict::new(d.dict.clone())),
                Vec::with_capacity(n),
            ),
            _ => nexdb_core::Column::with_capacity(table.columns[c.index()].data_type, n),
        })
        .collect();
    let mut row_ids = Vec::with_capacity(n);
    let mut own = own.iter().peekable();
    let push_own = |out: &mut Vec<nexdb_core::Column>, row: &Row| {
        for (col, c) in out.iter_mut().zip(columns) {
            col.push(row.slot(table, *c));
        }
    };
    for (i, id) in committed.row_ids.iter().enumerate() {
        while let Some((o, row)) = own.next_if(|(o, _)| o < id) {
            push_own(&mut out, row);
            row_ids.push(*o);
        }
        for (col, src) in out.iter_mut().zip(&committed.columns) {
            col.push_from(src, i);
        }
        row_ids.push(*id);
    }
    for (o, row) in own {
        push_own(&mut out, row);
        row_ids.push(*o);
    }
    Batch {
        row_ids,
        columns: out,
    }
}

/// Index read paths of [`Txn`] (Phase 11 item 4; item 7: one root per query).
impl Txn<'_> {
    /// Resolves and validates an index query: index in the snapshot's catalog, then the value
    /// type (`Null` is a mismatch). The scan references perform the same checks.
    fn index_query(&self, i: IndexId, value: Option<&Value>) -> Result<IndexDef> {
        let store = &*self.catalog;
        let def = store
            .catalog
            .index_def(self.snapshot.catalog_version, i)?
            .clone();
        // Phase 23: the bitmap reads refuse an ordered index (its reads are `index_range`).
        if def.is_ordered() {
            return Err(Error::Unsupported {
                message: format!(
                    "index {:?} is an ordered index, not a bitmap index",
                    def.name
                ),
            });
        }
        if let Some(value) = value {
            let table = store
                .catalog
                .table_def(self.snapshot.catalog_version, def.table)?;
            // Phase 24b (M5): a banded position is read by band number (`Int64`, 0..=len).
            let admitted = match &def.bitmap_positions()[0].bands {
                Some(b) => matches!(value, Value::Int64(n)
                    if usize::try_from(*n).is_ok_and(|n| n <= b.len())),
                None => table.columns[def.bitmap_column().index()]
                    .data_type
                    .admits(value),
            };
            if !admitted {
                return Err(Error::TypeMismatch {
                    column: def.bitmap_column(),
                });
            }
        }
        Ok(def)
    }

    /// Loads one root covering `read_ts` (ADR 0008: atomic capture; bitmaps and D of the same
    /// commit). The forced path: while the index is being rebuilt after a failure, waits up to
    /// `EngineConfig::reattach_wait` for the re-attach (Phase 11 spec, "Queries during a
    /// rebuild"), else `NotCovered` at once; `Closed` when the engine closes during the wait.
    pub(crate) fn index_capture(&self, def: &IndexDef, wait: bool) -> Result<LiveRoot<IndexRoot>> {
        let ts = self.snapshot.read_ts;
        // Phase 23 (ADR 0030 decision 7): an index of the snapshot's catalog without state
        // was dropped since: `NotCovered` at every snapshot.
        let shared = self.engine.index_state(def.id).ok_or(Error::NotCovered {
            table: def.table,
            requested: ts,
            coverage: None,
        })?;
        let closed = || self.engine.close.is_closed();
        let covered = if wait {
            shared.rep.covered_or_wait(
                &self.engine.locks,
                ts,
                self.engine.clock(),
                self.engine.config.reattach_wait,
                &closed,
            )
        } else {
            shared.rep.covered(&self.engine.locks, ts)
        };
        // Phase 26: a forced query waiting for a re-attach at the close returns `Closed` (no
        // task re-attaches it any more).
        if wait && covered.is_err() && closed() {
            return Err(Error::Closed);
        }
        covered.map_err(|coverage| Error::NotCovered {
            table: def.table,
            requested: ts,
            coverage,
        })
    }

    /// Committed rows holding `value` at `read_ts`, ascending, without the rows this
    /// transaction wrote (Phase 7c spec, "Exact candidates"): candidates outside the dirty set
    /// are exact; dirty ones are rechecked against the authority.
    fn committed_matches(
        &self,
        def: &IndexDef,
        captured: &IndexRoot,
        value: &Value,
        authority: &dyn TableReader,
    ) -> Result<Vec<RowId>> {
        let Some(bits) = captured.position(0).bitmaps.get(value) else {
            self.count_index_scan(0, 0, 0);
            return Ok(Vec::new());
        };
        // Candidates in bitmap order (ascending); the dirty ones are rechecked with one
        // `multi_get` of the indexed column (Phase 21).
        let mut candidates = Vec::with_capacity(usize::try_from(bits.len()).unwrap_or(0));
        let mut dirty = Vec::new();
        for seq in bits.iter() {
            let id = RowId::new(seq);
            if self.writes.contains_key(&(def.table, id)) {
                continue; // the own write wins
            }
            let is_dirty = captured.position(0).dirty.contains(seq);
            if is_dirty {
                dirty.push(id);
            }
            candidates.push((id, is_dirty));
        }
        let matching = self.dirty_matches(authority, def, &dirty, value)?;
        let rechecked = dirty.len();
        let false_positives = rechecked - matching.len();
        let ids: Vec<RowId> = candidates
            .into_iter()
            .filter(|(id, is_dirty)| !is_dirty || matching.binary_search(id).is_ok())
            .map(|(id, _)| id)
            .collect();
        self.count_index_scan(
            usize::try_from(bits.len()).unwrap_or(usize::MAX),
            rechecked,
            false_positives,
        );
        Ok(ids)
    }

    /// Of the dirty candidates `ids` (ascending), those whose committed row holds `value` in
    /// the indexed column at `read_ts`: one `multi_get` of that column (Phase 21), conformed to
    /// the snapshot's definition (`Row::slot`).
    fn dirty_matches(
        &self,
        authority: &dyn TableReader,
        def: &IndexDef,
        ids: &[RowId],
        value: &Value,
    ) -> Result<Vec<RowId>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let table = self.table_def_unguarded(def.table)?;
        let fetched = authority.multi_get(
            self.snapshot.read_ts,
            ids,
            Projection::Columns {
                def: &table,
                columns: &[def.bitmap_column()],
            },
        )?;
        let batch = fetched.into_batch().expect("a projected read");
        // Phase 24b (M5): compared by code (band) at the position.
        let position = &def.bitmap_positions()[0];
        Ok(batch
            .row_ids
            .iter()
            .enumerate()
            .filter(|(j, _)| position.code_of(&batch.columns[0].get(*j)) == *value)
            .map(|(_, id)| *id)
            .collect())
    }

    pub(crate) fn count_index_scan(
        &self,
        candidates: usize,
        rechecked: usize,
        false_positives: usize,
    ) {
        let stats = &self.engine.index_stats;
        stats.index_scans.fetch_add(1, Ordering::Relaxed);
        stats.candidates.fetch_add(candidates, Ordering::Relaxed);
        stats.rechecked.fetch_add(rechecked, Ordering::Relaxed);
        stats
            .false_positives
            .fetch_add(false_positives, Ordering::Relaxed);
    }

    /// The transaction's own inserted and updated rows of `def`'s table whose code at its
    /// position is `value` (Phase 24b, M5: the band of a banded position), in `RowId` order.
    fn own_matches(&self, def: &IndexDef, value: &Value) -> Vec<(RowId, &Row)> {
        let table = def.table;
        let position = &def.bitmap_positions()[0];
        let column = position.column.index();
        self.writes
            .range((table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == table)
            .filter_map(|((_, id), op)| match op {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)
                    // slot: own rows have the snapshot's slot count
                    if position.code_of(&row.values()[column]) == *value =>
                {
                    Some((*id, row))
                }
                _ => None,
            })
            .collect()
    }

    /// Rows whose current value in the indexed column equals `value`, in `RowId` order, through
    /// the bitmap index (ADR 0008); `NotCovered` if the index cannot answer this snapshot.
    /// `wait`: a forced query waits for a re-attach after a failure (`reattach_wait`); the
    /// automatic planner does not (Phase 11 spec, "Queries during a rebuild").
    pub(crate) fn index_lookup_unguarded(
        &self,
        i: IndexId,
        value: &Value,
        wait: bool,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.index_capture(&def, wait)?;
        let ts = self.snapshot.read_ts;
        let authority = self.reader_of(def.table);
        let conform = self.conformer(def.table)?;
        let ids = self.committed_matches(&def, &captured, value, &*authority)?;
        // Phase 21: one `multi_get` of the exact ids; each must be visible.
        let fetched = authority.multi_get(ts, &ids, Projection::Rows)?.into_rows();
        if let Some(missing) = first_missing(&ids, fetched.iter().map(|(id, _, _)| *id)) {
            return Err(self.missing_index_row(missing).expect_err("never a row"));
        }
        let committed: Vec<(RowId, Row)> = fetched
            .into_iter()
            .map(|(id, _, row)| (id, conform.row(row)))
            .collect();
        let own = self.own_matches(&def, value);
        Ok(merge_by_id(
            committed,
            own.into_iter().map(|(id, r)| (id, r.clone())),
        ))
    }

    /// The rows of [`Txn::index_lookup`] as a batch of `columns` (table columns, in this order)
    /// (Phase 7c spec, "Index scan returning a batch"): values come from the table's store
    /// (Phase 25b: no projection fetch source); no row is cloned.
    pub(crate) fn index_scan_unguarded(
        &self,
        i: IndexId,
        value: &Value,
        columns: &[ColumnId],
        wait: bool,
    ) -> Result<Batch> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.index_capture(&def, wait)?;
        let table = self.table_def(def.table)?;
        let authority = self.reader_of(def.table);
        let ids = self.committed_matches(&def, &captured, value, &*authority)?;
        // No columns: the exact ids are the answer.
        let committed = self.fetch_from_store(&*authority, &table, &ids, columns)?;
        debug_assert_eq!(committed.row_ids, ids);
        let own = self.own_matches(&def, value);
        Ok(merge_batch(committed, &own, &table, columns))
    }

    /// Values of `ids` (visible at `read_ts`) from the authority, typed.
    pub(crate) fn fetch_from_store(
        &self,
        authority: &dyn TableReader,
        table: &nexdb_core::TableDef,
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if columns.is_empty() {
            return Ok(Batch {
                row_ids: ids.to_vec(),
                columns: Vec::new(),
            });
        }
        self.engine
            .index_stats
            .store_fetches
            .fetch_add(1, Ordering::Relaxed);
        // Phase 21: one projected `multi_get` (the storage may decode only `columns`).
        let batch = authority
            .multi_get(
                self.snapshot.read_ts,
                ids,
                Projection::Columns {
                    def: table,
                    columns,
                },
            )?
            .into_batch()
            .expect("a projected read");
        if let Some(missing) = first_missing(ids, batch.row_ids.iter().copied()) {
            return Err(self.missing_index_row(missing).expect_err("never a row"));
        }
        Ok(batch)
    }

    /// Number of visible rows per value of the indexed column (no zeros), in value order,
    /// through the bitmap index (Phase 7c spec, "Facet counts"): cardinalities for clean rows,
    /// rechecks for dirty ones, then the transaction's own writes.
    pub(crate) fn facet_counts_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let captured = self.index_capture(&def, true)?;
        let ts = self.snapshot.read_ts;
        let authority = self.reader_of(def.table);
        let table = self.table_def_unguarded(def.table)?;
        let mut counts: BTreeMap<Value, i64> = BTreeMap::new();
        let (mut candidates, mut rechecked, mut false_positives) = (0u64, 0, 0);
        for (value, bits) in captured.position(0).bitmaps.iter() {
            candidates += bits.len();
            let mut n = i64::try_from(bits.len() - bits.and_len(&captured.position(0).dirty))
                .expect("fits");
            // Phase 21: the dirty candidates (ascending) rechecked with one `multi_get`.
            let dirty: Vec<RowId> = bits
                .iter_and(&captured.position(0).dirty)
                .map(RowId::new)
                .collect();
            let matching = self.dirty_matches(&*authority, &def, &dirty, value)?.len();
            rechecked += dirty.len();
            false_positives += dirty.len() - matching;
            n += i64::try_from(matching).expect("fits");
            *counts.entry(value.clone()).or_default() += n;
        }
        // The committed versions the write set replaces, with one `multi_get` (write-set
        // order is ascending `RowId`).
        let own: Vec<(RowId, &WriteOp)> = self
            .writes
            .range((def.table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == def.table)
            .map(|((_, id), op)| (*id, op))
            .collect();
        let own_ids: Vec<RowId> = own.iter().map(|(id, _)| *id).collect();
        let replaced = authority
            .multi_get(
                ts,
                &own_ids,
                Projection::Columns {
                    def: &table,
                    columns: &[def.bitmap_column()],
                },
            )?
            .into_batch()
            .expect("a projected read");
        // Phase 24b (M5): by code (band) at the position.
        let position = &def.bitmap_positions()[0];
        for j in 0..replaced.row_ids.len() {
            *counts
                .entry(position.code_of(&replaced.columns[0].get(j)))
                .or_default() -= 1;
        }
        for (_, op) in own {
            if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) = op {
                // slot: own rows have the snapshot's slot count
                let value = position.code_of(&row.values()[def.bitmap_column().index()]);
                *counts.entry(value).or_default() += 1;
            }
        }
        self.count_index_scan(
            usize::try_from(candidates).unwrap_or(usize::MAX),
            rechecked,
            false_positives,
        );
        Ok(counts
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(v, n)| (v, usize::try_from(n).expect("positive")))
            .collect())
    }

    /// The index lookup computed from the row store: the reference and fallback path.
    pub(crate) fn lookup_by_scan_unguarded(
        &self,
        i: IndexId,
        value: &Value,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let position = def.bitmap_positions()[0].clone();
        let column = position.column.index();
        // Phase 24b (M5): by code (band) at the position.
        let committed: Vec<(RowId, Row)> = self
            .scan_committed(&*self.reader_of(def.table), def.table)?
            .into_iter()
            .filter(|(_, row)| position.code_of(&row.values()[column]) == *value) // slot: conformed
            .collect();
        Ok(overlay(committed, &self.writes, def.table, |row| {
            // slot: own rows have the snapshot's slot count
            position.code_of(&row.values()[column]) == *value
        }))
    }

    /// The facet counts computed from the row store: the reference and fallback path.
    pub(crate) fn facets_by_scan_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let committed = self.scan_committed(&*self.reader_of(def.table), def.table)?;
        let rows = overlay(committed, &self.writes, def.table, |_| true);
        Ok(facets(&rows, &def.bitmap_positions()[0]))
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{Engine, EngineConfig, ReadTxn};
    use nexdb_core::{ColumnDef, ColumnId, DataType, TableDefInput};
    use nexdb_log::SimVfs;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    const T: TableId = TableId::ZERO;
    const I: IndexId = IndexId::ZERO;

    fn engine_with(config: EngineConfig) -> Engine {
        let e = Engine::create(std::sync::Arc::new(SimVfs::new(1)), config).unwrap();
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "cat".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        e.create_index("i", T, ColumnId::new(1)).unwrap();
        e
    }

    fn engine(work_batch: usize) -> Engine {
        engine_with(EngineConfig {
            stream_capacity: 8,
            test: crate::TestHooks {
                work_batch,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        })
    }

    fn attach(e: &Engine) {
        while e.maintain() != crate::Step::Idle {}
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Attached));
    }

    fn shared(e: &Engine) -> Arc<IndexShared> {
        e.index_state(I).unwrap()
    }

    /// Runs `f` on the attached writer, under the commit section (no authority read in `f`).
    fn with_writer<R>(e: &Engine, f: impl FnOnce(&mut IndexWriter) -> R) -> R {
        let mut guard = e.commit_section().unwrap();
        let writer = guard
            .sync
            .get_mut(RepId::Index(I))
            .unwrap()
            .as_any_mut()
            .downcast_mut::<IndexWriter>()
            .unwrap();
        f(writer)
    }

    /// Superset invariant and exactness of clean rows (Phase 7c spec, "Dirty set") at `ts`,
    /// from one published root, checked against the authority; whether the index covered `ts`.
    fn check_superset(e: &Engine, ts: Timestamp) -> bool {
        let Ok(root) = shared(e).rep.covered(&e.locks, ts) else {
            return false;
        };
        let committed: BTreeMap<_, _> =
            crate::table::read_all(&*e.table(T).unwrap().reader, ts, crate::locks::WORK_BOUND)
                .unwrap()
                .into_iter()
                .collect();
        // Phase 24b: by code (band) at every position of the index.
        let shared = shared(e);
        for p in 0..shared.positions.len() {
            for (id, row) in &committed {
                let value = &*shared.row_code(p, row);
                assert!(
                    root.position(p)
                        .bitmaps
                        .get(value)
                        .is_some_and(|b| b.contains(id.sequence)),
                    "{id:?} = {value:?} missing at {ts}"
                );
            }
            for (value, bits) in root.position(p).bitmaps.iter() {
                assert!(!bits.is_empty(), "an empty bitmap stays in the map");
                for seq in bits.iter().filter(|s| !root.position(p).dirty.contains(*s)) {
                    let row = committed.get(&RowId::new(seq));
                    assert!(
                        row.is_some_and(|r| *shared.row_code(p, r) == *value),
                        "clean row {seq} has a bit for {value:?} at {ts} but is {row:?}"
                    );
                }
            }
            let by_ts: Vec<u64> = root
                .position(p)
                .dirty_by_ts
                .iter()
                .map(|((_, s), ())| *s)
                .collect();
            let mut sorted = by_ts.clone();
            sorted.sort_unstable();
            assert_eq!(
                sorted,
                root.position(p).dirty.iter().collect::<Vec<_>>(),
                "D and its order"
            );
        }
        true
    }

    /// The writer's private state agrees with the authority at `visible_ts` and with its root:
    /// `latest` holds every row's latest value, D = `dirty_since` = `dirty_values`, a dirty
    /// row's bits are exactly its codes, which include its latest value, and a clean row's
    /// bits are exactly its latest value (Phase 14 item 4: equality, was ⊆).
    fn check_writer(e: &Engine) {
        let ts = e.visible_ts();
        let all =
            crate::table::read_all(&*e.table(T).unwrap().reader, ts, crate::locks::WORK_BOUND)
                .unwrap();
        let positions = shared(e).positions.len();
        for p in 0..positions {
            let rows: BTreeMap<u64, Value> = all
                .iter()
                .map(|(id, row)| (id.sequence, shared(e).row_code(p, row).into_owned()))
                .collect();
            with_writer(e, |w| {
                let max = rows.keys().max().copied().unwrap_or(0) + 64;
                for seq in 0..max {
                    assert_eq!(
                        w.positions[p]
                            .latest
                            .get(seq)
                            .map(|c| w.positions[p].codes.value(c).clone()),
                        rows.get(&seq).cloned(),
                        "latest of {seq}"
                    );
                }
                assert_eq!(w.positions[p].latest.rows(), rows.len() as u64);
                assert_eq!(w.root.rows, rows.len() as u64);
                let dirty: Vec<u64> = w.positions[p].dirty_since.keys().copied().collect();
                assert_eq!(
                    dirty,
                    w.positions[p]
                        .dirty_values
                        .keys()
                        .copied()
                        .collect::<Vec<_>>()
                );
                assert_eq!(dirty, w.root.positions[p].dirty.iter().collect::<Vec<_>>());
                let by_ts: BTreeSet<(Timestamp, u64)> = w.positions[p]
                    .dirty_since
                    .iter()
                    .map(|(s, t)| (*t, *s))
                    .collect();
                assert_eq!(
                    by_ts,
                    w.root.positions[p]
                        .dirty_by_ts
                        .iter()
                        .map(|(k, ())| *k)
                        .collect()
                );
                // Phase 14 item 4: a dirty row's bits are exactly its dirty codes (which include
                // its latest value), a clean row's exactly its latest value.
                w.check_rules_at(p, max);
            });
        }
    }

    fn put(e: &EngineInner, key: i64, cat: i64) -> Timestamp {
        let mut tx = e.begin();
        match tx.get_by_pk(T, &[Value::Int64(key)]).unwrap() {
            Some((rid, _)) => tx
                .update(T, rid, Row::new(vec![Value::Int64(key), Value::Int64(cat)]))
                .unwrap(),
            None => {
                tx.insert(T, Row::new(vec![Value::Int64(key), Value::Int64(cat)]))
                    .unwrap();
            }
        }
        tx.commit().unwrap().unwrap()
    }

    fn delete(e: &EngineInner, key: i64) {
        let mut tx = e.begin();
        if let Some((rid, _)) = tx.get_by_pk(T, &[Value::Int64(key)]).unwrap() {
            tx.delete(T, rid).unwrap();
            tx.commit().unwrap();
        }
    }

    /// Prunes the authority completely at `horizon`, then runs one index prune pass, calling
    /// `after` after every install.
    fn prune_pass(e: &Engine, horizon: Timestamp, mut after: impl FnMut()) {
        for t in e.tables() {
            while t.gc.prune(horizon, 2).more {}
        }
        e.prune_index(&shared(e), horizon, &mut after);
    }

    /// Phase 11 exit criterion 4 (port of Phase 10's `per_row_prune_matches_p0_dirty_set`):
    /// with `work_batch` 1–3, the superset invariant and exactness outside D hold after every
    /// commit and every prune install, at every pinned snapshot; after complete passes without
    /// concurrent commits D equals P0's rule (rows last touched at or below the horizon that
    /// are reclaimed or settled leave it); the writer's `latest` and `dirty_values` agree with
    /// the authority. Some seeds commit to batch rows between batch selection and keep-set
    /// capture (the prune hook): rows changed after their batch are pruned only of bits no
    /// retained version needs, and stay dirty.
    #[test]
    fn per_row_prune_matches_p0_dirty_set() {
        let (mut passes, mut raced, mut kept, mut skipped) = (0, 0, 0, 0);
        for seed in 0..60 {
            let mut rng = ChaCha8Rng::seed_from_u64(seed);
            let e = engine(rng.random_range(1..=3));
            let races = seed % 3 == 0;
            if races {
                let mut hook_rng = ChaCha8Rng::seed_from_u64(seed + 1_000);
                e.set_index_prune_hook(
                    I,
                    Some(Box::new(move |e, batch| {
                        if hook_rng.random_bool(0.3) {
                            let seq = batch[hook_rng.random_range(0..batch.len())];
                            let mut tx = e.begin();
                            let rid = RowId::new(seq);
                            if let Some(row) = tx.get(T, rid).unwrap() {
                                let key = row.values()[0].clone();
                                let cat = Value::Int64(hook_rng.random_range(0..4));
                                tx.update(T, rid, Row::new(vec![key, cat])).unwrap();
                                tx.commit().unwrap();
                            }
                        }
                    })),
                );
            }
            let mut pins: Vec<ReadTxn<'_>> = Vec::new();
            let mut next_id = 0_i64;
            attach(&e);
            for _ in 0..60 {
                match rng.random_range(0..10) {
                    0..=5 => {
                        let key = rng.random_range(0..next_id.max(1));
                        let cat = rng.random_range(0..3);
                        if rng.random_bool(0.3) {
                            put(&e, next_id, cat);
                            next_id += 1;
                        } else if rng.random_bool(0.2) {
                            delete(&e, key);
                        } else {
                            put(&e, key, cat);
                        }
                        check_superset(&e, e.visible_ts());
                    }
                    6 => pins.push(e.read_at(e.visible_ts()).unwrap()),
                    7 if !pins.is_empty() => {
                        pins.swap_remove(rng.random_range(0..pins.len()));
                    }
                    _ => {
                        let horizon = e.horizons().version;
                        let before: BTreeMap<u64, Timestamp> =
                            with_writer(&e, |w| w.positions[0].dirty_since.clone());
                        let visible = e.visible_ts();
                        prune_pass(&e, horizon, || {
                            for pin in &pins {
                                assert!(check_superset(&e, pin.snapshot().read_ts));
                            }
                            assert!(check_superset(&e, e.visible_ts()));
                        });
                        check_writer(&e);
                        if e.visible_ts() != visible {
                            raced += 1;
                            continue; // the hook committed: P0's rule needs a quiet pass
                        }
                        // P0's rule over the whole dirty set, with keep-sets of every row.
                        let all: Vec<u64> = before.keys().copied().collect();
                        let keeps = row_keeps_bounded(
                            &*e.table(T).unwrap().gc,
                            &shared(&e),
                            0,
                            horizon,
                            &all,
                            usize::MAX,
                        )
                        .unwrap();
                        let expected: BTreeMap<u64, Timestamp> = before
                            .into_iter()
                            .filter(|(seq, since)| {
                                !(*since <= horizon
                                    && keeps
                                        .rows
                                        .get(seq)
                                        .is_none_or(|k| k.as_ref().is_some_and(|k| k.settled)))
                            })
                            .collect();
                        assert_eq!(
                            with_writer(&e, |w| w.positions[0].dirty_since.clone()),
                            expected,
                            "seed {seed}"
                        );
                        passes += 1;
                    }
                }
            }
            let st = &e.index_stats;
            kept += st.bits_kept_for_older.load(StdRelaxed);
            skipped += st.prune_rows_skipped.load(StdRelaxed);
        }
        eprintln!("passes {passes}, raced {raced}, kept for older {kept}, rows skipped {skipped}");
        assert!(passes > 200, "complete passes checked: {passes}");
        assert!(
            raced > 20,
            "passes with commits between batch and keep-sets: {raced}"
        );
        assert!(kept > 5, "bits kept for an older retained version: {kept}");
    }

    /// The RFC 8.4 per-row rule: a row changed after its keep-set was captured (`dirty_since
    /// > C`) is skipped by the install: it stays dirty and keeps every bit, including the one
    /// its newer version set (fails with the `dirty_since ≤ C` check removed).
    #[test]
    fn a_row_changed_after_its_keep_set_is_skipped() {
        let e = engine(1_024);
        put(&e, 1, 0);
        attach(&e);
        put(&e, 1, 1); // dirty: bits 0 and 1
        let horizon = e.visible_ts();
        let s = shared(&e);
        let root = s.rep.covered(&e.locks, horizon).unwrap();
        let batch = select_batch(&root, 0, horizon, &PruneCursor::default(), 8);
        drop(root);
        assert_eq!(batch.len(), 1);
        let seqs: Vec<u64> = batch.iter().map(|(_, s)| *s).collect();
        let keeps = row_keeps_bounded(&*e.table(T).unwrap().gc, &s, 0, horizon, &seqs, 8).unwrap();
        put(&e, 1, 2); // after C, applied before the install
        let (_, done) = with_writer(&e, |w| {
            w.install_prune(
                0,
                horizon,
                &batch,
                &keeps,
                PruneCursor::default(),
                8,
                PRUNE_INSTALL_CONTAINERS,
            )
        });
        assert_eq!(done.codes, 0, "skipped: no code handled");
        assert_eq!(e.index_stats.prune_rows_skipped.load(StdRelaxed), 1);
        with_writer(&e, |w| {
            assert!(w.root.positions[0].dirty.contains(seqs[0]), "still dirty");
            for cat in 0..3 {
                assert!(
                    w.root
                        .position(0)
                        .bitmaps
                        .get(&Value::Int64(cat))
                        .is_some_and(|b| b.contains(seqs[0])),
                    "bit {cat} kept"
                );
            }
        });
        // Without a newer change, the next pass prunes the old bits and cleans the row.
        e.gc();
        let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
        assert!(!root.position(0).dirty.contains(seqs[0]));
        assert_eq!(
            root.position(0).bitmaps.len(),
            1,
            "only the latest value's bit"
        );
        drop(root);
        check_superset(&e, e.visible_ts());
        check_writer(&e);
    }

    use std::sync::atomic::Ordering::Relaxed as StdRelaxed;

    /// Code review of items 6 and 7, finding 1: a row whose codes are split across two
    /// installs of one pass (one code per install) keeps code `11` in the first install; if the
    /// second install's keep-set no longer keeps `11` (here a crafted keep-set that reports the
    /// row reclaimed), the row must stay in D with its bit, for a later pass to judge the code
    /// again (fails without the "every remaining code is kept" check). Through the protocol
    /// the keep-set of an unchanged row cannot shrink between installs (see the review log),
    /// so this drives `install_prune` directly.
    #[test]
    fn a_split_row_leaves_d_only_if_the_last_keep_set_keeps_every_code() {
        let e = engine(1);
        attach(&e);
        put(&e, 1, 11); // code 0
        put(&e, 1, 10); // code 1
        put(&e, 1, 11); // codes {0, 1}, latest 11
        let horizon = e.visible_ts();
        let s = shared(&e);
        let root = s.rep.covered(&e.locks, horizon).unwrap();
        let batch = select_batch(&root, 0, horizon, &PruneCursor::default(), 8);
        drop(root);
        let seq = batch[0].1;
        let keeps = row_keeps_bounded(&*e.table(T).unwrap().gc, &s, 0, horizon, &[seq], 8).unwrap();
        let (cursor, done) = with_writer(&e, |w| {
            w.install_prune(0, horizon, &batch, &keeps, PruneCursor::default(), 1, 64)
        });
        assert_eq!(done.codes, 1, "code 0 (11) kept");
        assert!(cursor.in_row.is_some(), "split inside the row");
        let reclaimed = Keeps {
            captured: keeps.captured,
            pruned_at: keeps.pruned_at,
            examined: 1,
            rows: BTreeMap::new(),
        };
        let (_, done) = with_writer(&e, |w| {
            w.install_prune(0, horizon, &batch, &reclaimed, cursor, 1, 64)
        });
        assert_eq!(done.codes, 1, "code 1 (10) removed");
        with_writer(&e, |w| {
            assert!(
                w.root.positions[0].dirty.contains(seq),
                "11 is not in the last keep-set"
            );
            assert!(
                w.root
                    .position(0)
                    .bitmaps
                    .get(&Value::Int64(11))
                    .is_some_and(|b| b.contains(seq))
            );
            assert!(w.root.positions[0].bitmaps.get(&Value::Int64(10)).is_none());
        });
        // The next pass, with the real keep-sets, settles the row.
        prune_pass(&e, e.visible_ts(), || {});
        assert!(check_superset(&e, e.visible_ts()));
        check_writer(&e);
        let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
        assert!(!root.position(0).dirty.contains(seq));
    }

    /// Hot row: one row updated through `values` distinct indexed values under a pin, then the
    /// pin released and GC run: every install handles at most `work_batch` codes and copies at
    /// most `PRUNE_INSTALL_CONTAINERS` containers, the row stays in D until its last code is
    /// handled, superset and exactness hold after every install, and at the end D is empty and
    /// only the latest value's bit of the row is left (P0's rule). With `companions`, every
    /// value is also held by another row of the same 2^16 chunk, so removing the hot row's bit
    /// copies a container instead of dropping an emptied chunk. Returns the installs.
    fn hot_row(work_batch: usize, values: i64, companions: bool) -> u64 {
        let e = engine(work_batch);
        put(&e, 0, 0);
        put(&e, 1, 0);
        if companions {
            let mut tx = e.begin();
            for v in 1..=values {
                tx.insert(
                    T,
                    Row::new(vec![Value::Int64(1_000_000 + v), Value::Int64(v)]),
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        attach(&e);
        let pin = e.begin_read_only();
        for v in 1..=values {
            put(&e, 0, v);
        }
        check_superset(&e, e.visible_ts());
        drop(pin);
        let horizon = e.horizons().version;
        let installs_before = e.sync_stats.prune_installs.load(StdRelaxed);
        let mut installs = 0;
        let s = shared(&e);
        prune_pass(&e, horizon, || {
            installs += 1;
            let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
            let left = with_writer(&e, |w| {
                w.positions[0].dirty_values.get(&0).map(BTreeSet::len)
            });
            assert_eq!(
                root.position(0).dirty.contains(0),
                left.is_some(),
                "the row stays in D until its last code"
            );
            drop(root);
            assert!(check_superset(&e, e.visible_ts()));
        });
        let st = &e.sync_stats;
        assert_eq!(
            st.prune_installs.load(StdRelaxed) - installs_before,
            installs
        );
        assert!(st.max_prune_install.load(StdRelaxed) <= work_batch as u64);
        assert!(st.max_prune_containers.load(StdRelaxed) <= PRUNE_INSTALL_CONTAINERS);
        let root = s.rep.covered(&e.locks, e.visible_ts()).unwrap();
        assert!(
            root.position(0).dirty.is_empty(),
            "settled after the last code"
        );
        let holding: Vec<&Value> = root
            .position(0)
            .bitmaps
            .iter()
            .filter(|(_, b)| b.contains(0))
            .map(|(v, _)| v)
            .collect();
        assert_eq!(
            holding,
            vec![&Value::Int64(values)],
            "only the latest value"
        );
        drop(root);
        check_writer(&e);
        installs
    }

    /// The hot row with the code bound limiting (`work_batch = 7`).
    #[test]
    fn hot_row_prune_installs_are_bounded_in_codes() {
        for companions in [false, true] {
            let installs = hot_row(7, 300, companions);
            assert!(installs >= 301 / 7, "about values / 7 installs: {installs}");
        }
    }

    /// The hot row with the container bound limiting (`work_batch = 1 024`): each removal from
    /// a distinct value's bitmap copies one container, so about values / 64 installs.
    #[test]
    fn hot_row_prune_installs_are_bounded_in_containers() {
        let installs = hot_row(1_024, 2_000, true);
        assert!(
            installs >= 2_000 / PRUNE_INSTALL_CONTAINERS,
            "about values / 64 installs: {installs}"
        );
    }

    /// `ValueCodes` capacity: with a test cap of 4 codes the fifth distinct value fails the
    /// apply, which disconnects the index (the commit succeeds, the engine is not poisoned).
    #[test]
    fn exhausted_value_codes_disconnect_the_index() {
        crate::synchronous::testing::quiet_injected_panics();
        let e = engine_with(EngineConfig {
            test: crate::TestHooks {
                max_index_codes: 4,
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        attach(&e);
        for v in 0..4 {
            put(&e, v, v);
        }
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Attached));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| put(&e, 9, 9)));
        assert!(caught.is_ok(), "the commit succeeds");
        assert!(!e.poisoned());
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Disconnected));
        assert_eq!(e.index_stats.disconnects.load(StdRelaxed), 1);
        assert_eq!(
            e.begin()
                .get_by_pk(T, &[Value::Int64(9)])
                .unwrap()
                .unwrap()
                .1
                .values()[1],
            Value::Int64(9)
        );
    }

    /// The index task prunes a position when its D is large (`|D_p| > max(4 096, rows / 8)`,
    /// Phase 24b: per position), at the version
    /// horizon GC last pruned the authorities at, loaded fresh at every pass: here GC skipped
    /// the index (its maintenance mutex was held) after publishing the horizon. Below the
    /// trigger, and when nothing is prunable, the step is idle.
    #[test]
    fn the_index_task_prunes_a_large_dirty_set_at_the_version_horizon() {
        let e = engine(1_024);
        let rows = 5_000;
        {
            let mut tx = e.begin();
            for k in 0..rows {
                tx.insert(T, Row::new(vec![Value::Int64(k), Value::Int64(0)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        attach(&e);
        let update = |e: &Engine, keys: std::ops::Range<i64>, cat: i64| {
            let mut tx = e.begin();
            for k in keys {
                let (rid, _) = tx.get_by_pk(T, &[Value::Int64(k)]).unwrap().unwrap();
                tx.update(T, rid, Row::new(vec![Value::Int64(k), Value::Int64(cat)]))
                    .unwrap();
            }
            tx.commit().unwrap();
        };
        let dirty = |e: &Engine| {
            shared(e)
                .rep
                .covered(&e.locks, e.visible_ts())
                .unwrap()
                .position(0)
                .dirty
                .len()
        };
        update(&e, 0..100, 1);
        let held = e.read_at(e.visible_ts()).unwrap();
        update(&e, 100..rows, 1);
        assert_eq!(dirty(&e), rows as u64);
        let gc_without_the_index = |e: &Engine| {
            let mutex = e.rep_mutex(RepId::Index(I)).unwrap();
            let _busy = mutex.lock().unwrap();
            e.gc(); // publishes the version horizon, skips the busy index
        };
        gc_without_the_index(&e);
        assert_eq!(e.index_stats.prunes_busy.load(StdRelaxed), 1);
        assert_eq!(
            e.version_horizon.load(Ordering::Acquire),
            held.snapshot().read_ts.get()
        );
        // Only the 100 rows changed at or below the held horizon are prunable.
        assert_eq!(e.maintain(), crate::Step::Progress);
        assert_eq!(dirty(&e), (rows - 100) as u64);
        // `maintain()` also steps LSM storage (Phase 13b): settle it first.
        e.maintain_storage();
        assert_eq!(
            e.maintain(),
            crate::Step::Idle,
            "nothing more at this horizon"
        );
        assert!(check_superset(&e, held.snapshot().read_ts));
        drop(held);
        gc_without_the_index(&e);
        assert_eq!(e.maintain(), crate::Step::Progress, "the fresh horizon");
        assert_eq!(dirty(&e), 0);
        assert!(check_superset(&e, e.visible_ts()));
        check_writer(&e);
        // Below the trigger: no pass.
        update(&e, 0..100, 2);
        gc_without_the_index(&e);
        let passes = e.index_stats.size_prunes.load(StdRelaxed);
        e.maintain_storage();
        assert_eq!(e.maintain(), crate::Step::Idle);
        assert_eq!(e.index_stats.size_prunes.load(StdRelaxed), passes);
        assert_eq!(dirty(&e), 100);
    }

    /// Phase 22 item 0: `dirty_inserts` counts rows entering D, once per row until a prune
    /// settles it; a row already in D adds nothing.
    #[test]
    fn dirty_inserts_count_rows_entering_d() {
        let e = engine(1_024);
        put(&e, 1, 0);
        put(&e, 2, 0);
        attach(&e);
        let start = e.index_dirty_inserts(I).unwrap();
        put(&e, 1, 1);
        put(&e, 1, 2); // already in D
        assert_eq!(e.index_dirty_inserts(I), Some(start + 1));
        put(&e, 2, 1);
        delete(&e, 2); // already in D
        assert_eq!(e.index_dirty_inserts(I), Some(start + 2));
        prune_pass(&e, e.visible_ts(), || {});
        assert_eq!(e.index_dirty_len(I), Some(0));
        put(&e, 1, 3); // left D, enters again
        assert_eq!(e.index_dirty_inserts(I), Some(start + 3));
        assert_eq!(e.index_dirty_inserts(IndexId::new(9)), None);
    }

    /// Phase 24 exit 1 (ADR 0031), on the reference, LSM and column-primary storages: random
    /// full-row updates and patches that keep or change `cat`, patches of another column,
    /// deletes, re-inserts, commits of one to three rows, read-only transactions pinned at
    /// past snapshots, and complete prune passes at the oldest pin. After every commit D,
    /// `dirty_inserts` and `unchanged_skips` equal a model of the rule (a row enters D only
    /// when its value changes, or on an insert or a delete; a row in D stays applied as
    /// before; a prune keeps the rows changed after its horizon and, with no pin, empties
    /// D), `check_writer` (with the full `check_rules`) passes, and at the visible snapshot
    /// and every pinned one the root covers the superset check passes and each value's
    /// lookup equals a filtered scan (review of items 1–2, M1). Seeds through
    /// `for_each_seed`, not proptest (spec note 4).
    #[test]
    fn dirty_on_change_matches_a_model_on_every_storage() {
        use crate::RowStorage;
        for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
            nexdb_model::seed::for_each_seed(4, |seed| {
                dirty_on_change_history(storage, seed, false);
            });
        }
    }

    /// Phase 24b (exit 1, M5: `apply_mutation`, `unchanged`, the build, the prune's keep-sets):
    /// the same model with the index **banded** at `[1]` (`cat` 0 is band 0, `cat` 1 and 2
    /// band 1, computed by the model's own comparison), created through `create_bitmap_index`
    /// (logged). A put or patch that keeps the band is skipped and counted even when `cat`
    /// changes; a crossing enters D; lookups by band equal a filtered scan.
    #[test]
    fn dirty_on_change_by_band_matches_a_model_on_every_storage() {
        use crate::RowStorage;
        for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
            nexdb_model::seed::for_each_seed(4, |seed| {
                dirty_on_change_history(storage, seed, true);
            });
        }
    }

    fn dirty_on_change_history(storage: crate::RowStorage, seed: u64, banded: bool) {
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(seed)),
            EngineConfig {
                row_storage: storage,
                stream_capacity: 8,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        if banded {
            let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
            e.create_bitmap_index(
                "i",
                T,
                &[nexdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands),
                }],
            )
            .unwrap();
        } else {
            e.create_index("i", T, ColumnId::new(1)).unwrap();
        }
        attach(&e);
        // The model's code of a `cat`: the value, or its band (its own comparison).
        let code = |cat: i64| if banded { i64::from(cat >= 1) } else { cat };
        let codes = if banded { 0..2 } else { 0..3 };
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        // The model: key -> (RowId, cat) of live rows; D as sequence -> the timestamp of the
        // row's newest applied mutation; the counters.
        let mut live: BTreeMap<i64, (RowId, i64)> = BTreeMap::new();
        let mut d: BTreeMap<u64, Timestamp> = BTreeMap::new();
        let (mut inserts, mut skips) = (0_u64, 0_u64);
        let (inserts0, skips0) = (
            e.index_dirty_inserts(I).unwrap(),
            e.index_unchanged_skips(I).unwrap(),
        );
        let row = |k: i64, cat: i64, w: i64| {
            Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
        };
        // Review of items 1–2 (M1): read-only transactions pinned at past snapshots, held
        // across commits and prunes; every snapshot the root still covers is checked.
        let mut pins: Vec<crate::Txn<'_>> = Vec::new();
        let (mut kept, mut changed, mut other, mut multi, mut checked_pins) = (0, 0, 0, 0, 0);
        for _ in 0..200 {
            let mut tx = e.begin();
            // One to three distinct keys per commit.
            let mut keys: Vec<i64> = (0..rng.random_range(1..=3))
                .map(|_| rng.random_range(0..24_i64))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            multi += usize::from(keys.len() > 1);
            let mut applied: Vec<u64> = Vec::new();
            for k in keys {
                let cat = rng.random_range(0..3_i64);
                match (live.get(&k).copied(), rng.random_range(0..10)) {
                    (None, _) => {
                        let id = tx.insert(T, row(k, cat, 0)).unwrap();
                        live.insert(k, (id, cat));
                        applied.push(id.sequence);
                    }
                    (Some((id, _)), 0) => {
                        tx.delete(T, id).unwrap();
                        live.remove(&k);
                        applied.push(id.sequence);
                    }
                    (Some((id, _)), 1..=2) => {
                        // A patch of another column: never a change, never a counted skip.
                        tx.update_columns(T, id, &[(ColumnId::new(2), Value::Int64(cat))])
                            .unwrap();
                        other += 1;
                    }
                    (Some((id, old)), n) => {
                        if n < 6 {
                            tx.update(T, id, row(k, cat, n)).unwrap();
                        } else {
                            tx.update_columns(T, id, &[(ColumnId::new(1), Value::Int64(cat))])
                                .unwrap();
                        }
                        live.insert(k, (id, cat));
                        if d.contains_key(&id.sequence) {
                            applied.push(id.sequence); // a row in D is applied as before
                        } else if code(old) == code(cat) {
                            skips += 1;
                            kept += 1;
                        } else {
                            applied.push(id.sequence);
                            changed += 1;
                        }
                    }
                }
            }
            let ts = tx.commit().unwrap().unwrap();
            for seq in applied {
                if d.insert(seq, ts).is_none() {
                    inserts += 1;
                }
            }
            if pins.len() < 3 && rng.random_bool(0.1) {
                pins.push(e.begin_read_only());
            }
            if !pins.is_empty() && rng.random_bool(0.25) {
                pins.swap_remove(rng.random_range(0..pins.len()));
            }
            if rng.random_bool(0.2) {
                // A complete prune at the oldest pinned snapshot (the visible one without a
                // pin): D keeps every row changed after the horizon and only rows of the
                // model's D; with no pin it empties.
                let horizon = pins
                    .iter()
                    .map(|p| p.snapshot().read_ts)
                    .min()
                    .unwrap_or_else(|| e.visible_ts());
                prune_pass(&e, horizon, || {});
                let after: BTreeSet<u64> = with_writer(&e, |w| {
                    w.positions[0].dirty_values.keys().copied().collect()
                });
                assert!(
                    after.iter().all(|seq| d.contains_key(seq)),
                    "{storage:?} seed {seed}: D after the prune within the model's"
                );
                assert!(
                    d.iter()
                        .filter(|(_, t)| **t > horizon)
                        .all(|(seq, _)| after.contains(seq)),
                    "{storage:?} seed {seed}: rows changed after the horizon stay in D"
                );
                if pins.is_empty() {
                    assert!(after.is_empty(), "{storage:?} seed {seed}: D empties");
                }
                d.retain(|seq, _| after.contains(seq));
            }
            let dirty: BTreeSet<u64> = with_writer(&e, |w| {
                w.positions[0].dirty_values.keys().copied().collect()
            });
            assert_eq!(
                dirty,
                d.keys().copied().collect::<BTreeSet<_>>(),
                "{storage:?} seed {seed}: D"
            );
            assert_eq!(
                e.index_dirty_inserts(I).unwrap() - inserts0,
                inserts,
                "{storage:?} seed {seed}: dirty_inserts"
            );
            assert_eq!(
                e.index_unchanged_skips(I).unwrap() - skips0,
                skips,
                "{storage:?} seed {seed}: unchanged skips"
            );
            check_writer(&e);
            assert!(check_superset(&e, e.visible_ts()));
            // Every pinned snapshot the root covers: superset and exactness outside D, and
            // each value's lookup equals a filtered scan at that snapshot.
            for pin in &pins {
                let at = pin.snapshot().read_ts;
                if !check_superset(&e, at) {
                    continue;
                }
                checked_pins += 1;
                let rows = pin.scan(T).unwrap();
                for v in codes.clone() {
                    let got: Vec<RowId> = pin
                        .index_lookup(I, &Value::Int64(v))
                        .unwrap()
                        .into_iter()
                        .map(|(id, _)| id)
                        .collect();
                    let want: Vec<RowId> = rows
                        .iter()
                        .filter(|(_, r)| matches!(r.values()[1], Value::Int64(c) if code(c) == v))
                        .map(|(id, _)| *id)
                        .collect();
                    assert_eq!(got, want, "{storage:?} seed {seed}: cat {v} at {at}");
                }
            }
        }
        assert!(
            kept >= 10 && changed >= 10 && other >= 10 && multi >= 50 && checked_pins >= 5,
            "{storage:?} seed {seed}: {kept} kept, {changed} changed, {other} other-column \
             patches, {multi} multi-row commits, {checked_pins} pinned checks"
        );
    }

    /// Phase 24b (exit 2, item 4b): a two-position index (`cat` banded at `[1]`, then `w`
    /// unbanded) against a model with one D per position, on every storage: each position
    /// applies only when its own code changes (a put, a patch naming its column, an insert or
    /// a delete); a patch of the other position's column leaves it untouched with nothing
    /// counted (review round 1 H2); the per-position dirty-insert and skip counters equal the
    /// model's; one apply per commit; `check_writer` and the superset rule hold per position,
    /// at the visible snapshot and at pins. Item 4c: each prune pass prunes every position,
    /// keeping in `D_p` exactly the rows the model allows (those changed after the horizon
    /// stay), and with no pin it empties every D.
    #[test]
    fn two_positions_match_a_model_of_one_dirty_set_each() {
        use crate::RowStorage;
        for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
            nexdb_model::seed::for_each_seed(4, |seed| two_position_history(storage, seed));
        }
    }

    #[allow(clippy::needless_range_loop)] // `p` indexes the model and the writer alike
    fn two_position_history(storage: crate::RowStorage, seed: u64) {
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(seed)),
            EngineConfig {
                row_storage: storage,
                stream_capacity: 8,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[
                nexdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands),
                },
                nexdb_core::BitmapColumn::plain(ColumnId::new(2)),
            ],
        )
        .unwrap();
        attach(&e);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        // The model: key -> (RowId, [cat band, w]); per position D (sequence -> ts) and the
        // counters.
        let band = |cat: i64| i64::from(cat >= 1);
        let mut live: BTreeMap<i64, (RowId, [i64; 2])> = BTreeMap::new();
        let mut d: [BTreeMap<u64, Timestamp>; 2] = Default::default();
        let (mut inserts, mut skips) = ([0_u64; 2], [0_u64; 2]);
        let by_position = |e: &Engine| {
            let v = |x: Vec<u64>| [x[0], x[1]];
            (
                v(e.index_dirty_inserts_by_position(I).unwrap()),
                v(e.index_unchanged_skips_by_position(I).unwrap()),
            )
        };
        let (inserts0, skips0) = by_position(&e);
        let row = |k: i64, cat: i64, w: i64| {
            Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
        };
        let mut pins: Vec<crate::Txn<'_>> = Vec::new();
        let (mut one_named, mut both, mut checked_pins, mut pruned) = (0, 0, 0, 0);
        for _ in 0..200 {
            let applies0 = e.index_stats.apply_commits.load(StdRelaxed);
            let mut tx = e.begin();
            let mut keys: Vec<i64> = (0..rng.random_range(1..=3))
                .map(|_| rng.random_range(0..24_i64))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            // Per position, the rows the commit applies.
            let mut applied: [Vec<u64>; 2] = Default::default();
            for k in keys {
                let (cat, w) = (rng.random_range(0..3_i64), rng.random_range(0..3_i64));
                match (live.get(&k).copied(), rng.random_range(0..10)) {
                    (None, _) => {
                        let id = tx.insert(T, row(k, cat, w)).unwrap();
                        live.insert(k, (id, [band(cat), w]));
                        applied[0].push(id.sequence);
                        applied[1].push(id.sequence);
                    }
                    (Some((id, _)), 0) => {
                        tx.delete(T, id).unwrap();
                        live.remove(&k);
                        applied[0].push(id.sequence);
                        applied[1].push(id.sequence);
                    }
                    (Some((id, old)), n) => {
                        // 1–3: patch `cat` only; 4–6: patch `w` only; 7–9: a full put.
                        let new = match n {
                            1..=3 => {
                                tx.update_columns(T, id, &[(ColumnId::new(1), Value::Int64(cat))])
                                    .unwrap();
                                one_named += 1;
                                [Some(band(cat)), None]
                            }
                            4..=6 => {
                                tx.update_columns(T, id, &[(ColumnId::new(2), Value::Int64(w))])
                                    .unwrap();
                                one_named += 1;
                                [None, Some(w)]
                            }
                            _ => {
                                tx.update(T, id, row(k, cat, w)).unwrap();
                                both += 1;
                                [Some(band(cat)), Some(w)]
                            }
                        };
                        let mut codes = old;
                        for p in 0..2 {
                            let Some(code) = new[p] else {
                                continue; // not named: untouched, nothing counted
                            };
                            codes[p] = code;
                            if d[p].contains_key(&id.sequence) || old[p] != code {
                                applied[p].push(id.sequence);
                            } else {
                                skips[p] += 1;
                            }
                        }
                        live.insert(k, (id, codes));
                    }
                }
            }
            let ts = tx.commit().unwrap().unwrap();
            assert_eq!(
                e.index_stats.apply_commits.load(StdRelaxed) - applies0,
                1,
                "{storage:?} seed {seed}: one apply per commit"
            );
            for p in 0..2 {
                for seq in &applied[p] {
                    if d[p].insert(*seq, ts).is_none() {
                        inserts[p] += 1;
                    }
                }
            }
            if pins.len() < 3 && rng.random_bool(0.1) {
                pins.push(e.begin_read_only());
            }
            if !pins.is_empty() && rng.random_bool(0.25) {
                pins.swap_remove(rng.random_range(0..pins.len()));
            }
            if rng.random_bool(0.2) {
                let horizon = pins
                    .iter()
                    .map(|p| p.snapshot().read_ts)
                    .min()
                    .unwrap_or_else(|| e.visible_ts());
                prune_pass(&e, horizon, || {});
                // Item 4c: every position is pruned, each by its own batch and keep-sets.
                for p in 0..2 {
                    let after: BTreeSet<u64> = with_writer(&e, |w| {
                        w.positions[p].dirty_values.keys().copied().collect()
                    });
                    assert!(
                        after.iter().all(|seq| d[p].contains_key(seq)),
                        "{storage:?} seed {seed}: D_{p} after the prune within the model's"
                    );
                    assert!(
                        d[p].iter()
                            .filter(|(_, t)| **t > horizon)
                            .all(|(seq, _)| after.contains(seq)),
                        "{storage:?} seed {seed}: rows changed after the horizon stay in D_{p}"
                    );
                    if pins.is_empty() {
                        assert!(after.is_empty(), "{storage:?} seed {seed}: D_{p} empties");
                    }
                    d[p].retain(|seq, _| after.contains(seq));
                }
                pruned += 1;
            }
            for p in 0..2 {
                let dirty: BTreeSet<u64> = with_writer(&e, |w| {
                    w.positions[p].dirty_values.keys().copied().collect()
                });
                assert_eq!(
                    dirty,
                    d[p].keys().copied().collect::<BTreeSet<_>>(),
                    "{storage:?} seed {seed}: D_{p}"
                );
                // D_p's order: each row at its newest applied change.
                let since: BTreeMap<u64, Timestamp> =
                    with_writer(&e, |w| w.positions[p].dirty_since.clone());
                assert_eq!(since, d[p], "{storage:?} seed {seed}: dirty_since of D_{p}");
            }
            let (ins, sk) = by_position(&e);
            for p in 0..2 {
                assert_eq!(
                    ins[p] - inserts0[p],
                    inserts[p],
                    "{storage:?} seed {seed}: inserts {p}"
                );
                assert_eq!(
                    sk[p] - skips0[p],
                    skips[p],
                    "{storage:?} seed {seed}: skips {p}"
                );
            }
            check_writer(&e);
            assert!(check_superset(&e, e.visible_ts()));
            for pin in &pins {
                checked_pins += usize::from(check_superset(&e, pin.snapshot().read_ts));
            }
        }
        assert!(
            one_named >= 30 && both >= 20 && checked_pins >= 5 && pruned >= 10,
            "{storage:?} seed {seed}: {one_named} one-column patches, {both} puts, \
             {checked_pins} pinned checks"
        );
    }

    /// Phase 24b (item 4c, spec "Prune"): the size trigger is per position, so the index task
    /// prunes only a position whose D is large (`D_w` above 4 096 rows, `D_cat` of three rows
    /// is left); a prune of a banded position under a pin keeps both bands of a row that
    /// crossed (its retained version's band), and after the pin only the latest band; an
    /// install raises the index-wide `lower`.
    #[test]
    fn prunes_run_per_position_with_their_own_trigger() {
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(8)),
            EngineConfig {
                stream_capacity: 8,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let rows = 4_200_i64;
        let row = |k: i64, cat: i64, w: i64| {
            Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
        };
        for start in (0..rows).step_by(1_000) {
            let mut tx = e.begin();
            for k in start..(start + 1_000).min(rows) {
                tx.insert(T, row(k, 0, 0)).unwrap();
            }
            tx.commit().unwrap();
        }
        let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(10)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[
                nexdb_core::BitmapColumn::plain(ColumnId::new(1)),
                nexdb_core::BitmapColumn {
                    column: ColumnId::new(2),
                    bands: Some(bands),
                },
            ],
        )
        .unwrap();
        attach(&e);
        let pin = e.begin_read_only();
        // Every row's `w` crosses (0 → 20: band 0 → 1); three rows' `cat` changes.
        for start in (0..rows).step_by(1_000) {
            let mut tx = e.begin();
            for k in start..(start + 1_000).min(rows) {
                let (rid, _) = tx.get_by_pk(T, &[Value::Int64(k)]).unwrap().unwrap();
                let cat = i64::from(k < 3);
                tx.update(T, rid, row(k, cat, 20)).unwrap();
            }
            tx.commit().unwrap();
        }
        let lens = |e: &Engine| {
            with_writer(e, |w| {
                w.positions
                    .iter()
                    .map(|p| p.dirty_values.len())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(lens(&e), [3, rows as usize]);
        let bits_of = |e: &Engine, seq: u64| {
            let root = shared(e).rep.covered(&e.locks, e.visible_ts()).unwrap();
            root.position(1)
                .bitmaps
                .iter()
                .filter(|(_, b)| b.contains(seq))
                .map(|(v, _)| v.clone())
                .collect::<Vec<_>>()
        };
        // Under the pin: the crossing rows keep the bits of both bands.
        prune_pass(&e, pin.snapshot().read_ts, || {});
        assert_eq!(bits_of(&e, 100), [Value::Int64(0), Value::Int64(1)]);
        assert_eq!(lens(&e), [3, rows as usize]);
        assert!(check_superset(&e, pin.snapshot().read_ts));
        drop(pin);
        // The index task at the version horizon: only `D_w` is above the trigger.
        let horizon = e.visible_ts();
        for t in e.tables() {
            while t.gc.prune(horizon, 2).more {}
        }
        e.version_horizon.store(horizon.get(), StdRelaxed);
        let size_prunes = e.index_stats.size_prunes.load(StdRelaxed);
        assert!(e.maintain_index(&shared(&e)));
        assert_eq!(e.index_stats.size_prunes.load(StdRelaxed), size_prunes + 1);
        assert_eq!(
            lens(&e),
            [3, 0],
            "position w pruned, cat left (below its trigger)"
        );
        assert_eq!(bits_of(&e, 100), [Value::Int64(1)], "only the latest band");
        let root = shared(&e).rep.covered(&e.locks, horizon).unwrap();
        assert_eq!(
            root.lower, horizon,
            "the install raised the index-wide lower"
        );
        drop(root);
        check_writer(&e);
        assert!(check_superset(&e, e.visible_ts()));
        // GC's pass prunes every position.
        prune_pass(&e, horizon, || {});
        assert_eq!(lens(&e), [0, 0]);
        check_writer(&e);
    }

    /// Phase 24b (exit 2, item 4b): a seven-position index (two banded) built by one scan
    /// (`build_rows_read` equals the table's visible rows), one apply per commit, and the
    /// per-position patch rule (review round 1 H2): a patch of `stock` on a row in `D_price`
    /// leaves `D_price`, the row's `dirty_since` and `dirty_by_ts` key at `price` and the
    /// `price` counters unchanged, live and through `replay_exact`.
    #[test]
    fn seven_positions_one_scan_one_apply_and_the_patch_rule() {
        let e =
            Engine::create(std::sync::Arc::new(SimVfs::new(7)), EngineConfig::default()).unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        // id, brand, category, color, size, material, price, stock
        let names = [
            "id", "brand", "category", "color", "size", "material", "price", "stock",
        ];
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: names.iter().map(|n| col(n)).collect(),
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let bands = |b: &[i64]| {
            nexdb_core::Bands::new(
                DataType::Int64,
                b.iter().map(|v| Value::Int64(*v)).collect(),
            )
            .unwrap()
        };
        let mut positions: Vec<nexdb_core::BitmapColumn> = (1..=5)
            .map(|c| nexdb_core::BitmapColumn::plain(ColumnId::new(c)))
            .collect();
        positions.push(nexdb_core::BitmapColumn {
            column: ColumnId::new(6),
            bands: Some(bands(&[100, 200])),
        });
        positions.push(nexdb_core::BitmapColumn {
            column: ColumnId::new(7),
            bands: Some(bands(&[1])),
        });
        let (price, stock) = (5, 6);
        let row = |k: i64, price: i64, stock: i64| {
            Row::new(
                [k, k % 3, k % 5, k % 7, k % 2, k % 4, price, stock]
                    .map(Value::Int64)
                    .to_vec(),
            )
        };
        for k in 0..40 {
            let mut tx = e.begin();
            tx.insert(T, row(k, 50 * k, k % 10)).unwrap();
            tx.commit().unwrap();
        }
        let read0 = e.index_stats.build_rows_read.load(StdRelaxed);
        e.create_bitmap_index("facets", T, &positions).unwrap();
        attach(&e);
        assert_eq!(
            e.index_stats.build_rows_read.load(StdRelaxed) - read0,
            40,
            "one build scan for seven positions"
        );
        check_writer(&e);
        // Key 1's price crosses (50 → 250: band 0 → 2) under a pin: D_price holds it.
        let pin = e.begin_read_only();
        let applies0 = e.index_stats.apply_commits.load(StdRelaxed);
        let mut tx = e.begin();
        let (rid, _) = tx.get_by_pk(T, &[Value::Int64(1)]).unwrap().unwrap();
        tx.update_columns(T, rid, &[(ColumnId::new(6), Value::Int64(250))])
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(e.index_stats.apply_commits.load(StdRelaxed) - applies0, 1);
        let seq = rid.sequence;
        let at_price = |e: &Engine| {
            with_writer(e, |w| {
                (
                    w.positions[price].dirty_since.get(&seq).copied(),
                    w.root.positions[price]
                        .dirty_by_ts
                        .iter()
                        .map(|(k, ())| *k)
                        .collect::<Vec<_>>(),
                    w.positions[price].dirty_values.get(&seq).cloned(),
                )
            })
        };
        let dirty_lens = |e: &Engine| {
            with_writer(e, |w| {
                w.positions
                    .iter()
                    .map(|p| p.dirty_values.len())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(dirty_lens(&e), [0, 0, 0, 0, 0, 1, 0], "only D_price");
        let before = at_price(&e);
        let counters = |e: &Engine| {
            (
                e.index_dirty_inserts_by_position(I).unwrap(),
                e.index_unchanged_skips_by_position(I).unwrap(),
            )
        };
        let (ins0, sk0) = counters(&e);
        // A stock patch (1 → 8: the same band) on that row.
        let mut tx = e.begin();
        tx.update_columns(T, rid, &[(ColumnId::new(7), Value::Int64(8))])
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            at_price(&e),
            before,
            "D_price, dirty_since and dirty_by_ts unchanged"
        );
        let (ins1, sk1) = counters(&e);
        assert_eq!(ins1, ins0, "no row entered any D");
        assert_eq!(sk1[price], sk0[price], "no skip counted at price");
        assert_eq!(
            sk1[stock],
            sk0[stock] + 1,
            "the in-band stock patch skipped at stock"
        );
        assert_eq!(dirty_lens(&e), [0, 0, 0, 0, 0, 1, 0]);
        check_writer(&e);
        // The same rule in `replay_exact` (review of items 4a–4b): a stock patch replayed into
        // the attached writer leaves position price exactly as it was, by value (bitmaps, D,
        // dirty codes, latest values) and `dirty_since`, both for the row in `D_price` and for
        // a row outside it (key 2), while stock replays its crossing.
        let patch = |row_id: RowId, stock_value: i64| RowMutation {
            table: T,
            row_id,
            op: MutationOp::Patch {
                base_ts: e.visible_ts(),
                slots: vec![(ColumnId::new(7), Value::Int64(stock_value))],
            },
        };
        let (other, _) = e.begin().get_by_pk(T, &[Value::Int64(2)]).unwrap().unwrap();
        let record = CommitRecord {
            commit_ts: e.visible_ts().next(),
            txn_id: nexdb_core::TxnId::new(999),
            catalog_version: nexdb_core::CatalogVersion::new(1),
            mutations: vec![patch(rid, 0), patch(other, 0)],
        };
        with_writer(&e, |w| {
            let price_state = |w: &IndexWriter| {
                (
                    w.image_at(price, 64),
                    w.positions[price].dirty_since.clone(),
                )
            };
            let before = price_state(w);
            assert!(before.0.dirty.contains(&seq) && !before.0.dirty.contains(&other.sequence));
            w.replay_exact(&record, &[None, None]).unwrap();
            assert_eq!(price_state(w), before, "replay: price untouched");
            // Stock crossed to band 0 for both rows in the replay.
            for s in [seq, other.sequence] {
                assert_eq!(
                    w.image_at(stock, 64).latest.get(&s),
                    Some(&Value::Int64(0)),
                    "row {s}"
                );
            }
        });
        drop(pin);
    }

    /// Phase 24b (review of items 4a–4b): a two-position writer (`cat` banded at `[1]`, `w`)
    /// built at `Tb`, then `replay_exact` of every later commit (puts, deletes, inserts and
    /// patches of either column, without images) and the settle, equals a fresh build at
    /// `visible_ts` at both positions.
    #[test]
    fn two_positions_replay_and_settle_equal_a_fresh_build() {
        let vfs = std::sync::Arc::new(SimVfs::new(12));
        let e = Engine::create(vfs.clone(), EngineConfig::default()).unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let row = |k: i64, cat: i64, w: i64| {
            Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)])
        };
        for k in 0..10 {
            let mut tx = e.begin();
            tx.insert(T, row(k, k % 3, k % 4)).unwrap();
            tx.commit().unwrap();
        }
        let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[
                nexdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands),
                },
                nexdb_core::BitmapColumn::plain(ColumnId::new(2)),
            ],
        )
        .unwrap();
        let build = |e: &Engine, at: Timestamp| {
            let mut w = IndexBuild {
                shared: shared(e),
                stats: e.index_stats.clone(),
                limit: u32::MAX - 1,
            }
            .build(e, at)
            .unwrap();
            let w: &mut IndexWriter = w.as_any_mut().downcast_mut().unwrap();
            std::mem::replace(
                w,
                IndexWriter::new(shared(e), e.index_stats.clone(), T, 1, at),
            )
        };
        let tb = e.visible_ts();
        let mut w = build(&e, tb);
        let mut rng = ChaCha8Rng::seed_from_u64(12);
        for _ in 0..60 {
            let mut tx = e.begin();
            let k = rng.random_range(0..14_i64);
            match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
                None => {
                    tx.insert(T, row(k, rng.random_range(0..3), rng.random_range(0..4)))
                        .unwrap();
                }
                Some((rid, _)) => match rng.random_range(0..4) {
                    0 => tx.delete(T, rid).unwrap(),
                    1 => tx
                        .update_columns(
                            T,
                            rid,
                            &[(ColumnId::new(1), Value::Int64(rng.random_range(0..3)))],
                        )
                        .unwrap(),
                    2 => tx
                        .update_columns(
                            T,
                            rid,
                            &[(ColumnId::new(2), Value::Int64(rng.random_range(0..4)))],
                        )
                        .unwrap(),
                    _ => tx
                        .update(
                            T,
                            rid,
                            row(k, rng.random_range(0..3), rng.random_range(0..4)),
                        )
                        .unwrap(),
                },
            }
            tx.commit().unwrap();
        }
        let records = nexdb_log::wal::read_wal(&*vfs, tb).unwrap().entries;
        for entry in &records {
            if let Record::Commit(c) = &entry.record {
                w.replay_exact(c, &vec![None; c.mutations.len()]).unwrap();
            }
        }
        let ts = e.visible_ts();
        let authority = e.table(T).unwrap().reader.clone();
        w.settle_loaded(&*authority, ts, 4, SettlePath::Auto)
            .unwrap();
        let fresh = build(&e, ts);
        for p in 0..2 {
            w.check_rules_at(p, 64);
            assert_eq!(w.image_at(p, 64), fresh.image_at(p, 64), "position {p}");
        }
    }

    /// Phase 24b item 6 (item 5's test, with the rule lifted; review round 2 L3): a logged
    /// index of two positions (`cat` banded at `[1]`, `w`) and a banded one-position index
    /// are persisted by a regular and a flushing checkpoint (kind 5 entries, `.idx` files),
    /// with rows of D under a pin; a help checkpoint writes no file (keeps or releases them);
    /// a crash reopen loads both from their files without a rebuild and replays the tail; the
    /// loaded and settled writers equal the row store at every position.
    #[test]
    fn multi_column_and_banded_index_files_load_at_open() {
        use nexdb_log::manifest::{DerivedState, RepKey};
        let vfs = SimVfs::new(14);
        let cfg = || EngineConfig {
            stream_capacity: 8,
            ..EngineConfig::default()
        };
        let e = Engine::create(std::sync::Arc::new(vfs.clone()), cfg()).unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat"), col("w")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        for k in 0..20 {
            put3(&e, k, k % 3, k % 4);
        }
        let bands = || nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(1)]).unwrap();
        let (two, _) = e
            .create_bitmap_index(
                "two",
                T,
                &[
                    nexdb_core::BitmapColumn {
                        column: ColumnId::new(1),
                        bands: Some(bands()),
                    },
                    nexdb_core::BitmapColumn::plain(ColumnId::new(2)),
                ],
            )
            .unwrap();
        assert_eq!(two, I);
        let (banded, _) = e
            .create_bitmap_index(
                "banded",
                T,
                &[nexdb_core::BitmapColumn {
                    column: ColumnId::new(2),
                    bands: Some(bands()),
                }],
            )
            .unwrap();
        attach(&e);
        assert!(e.wait_for_index(banded, e.visible_ts(), std::time::Duration::from_secs(60)));
        let persisted = |e: &Engine, what: &str| {
            let m = e.current_manifest();
            for i in [two, banded] {
                assert!(
                    m.derived[&RepKey::Index(i)].persisted().is_some(),
                    "{what}: {i:?} {:?}",
                    m.derived[&RepKey::Index(i)]
                );
            }
            m
        };
        e.checkpoint().unwrap();
        persisted(&e, "regular");
        let pin = e.begin_read_only();
        for k in 0..10 {
            put3(&e, k, (k + 1) % 3, (k + 2) % 4);
        }
        e.checkpoint_flushing().unwrap();
        let m = persisted(&e, "flushing");
        assert!(
            with_writer(&e, |w| w
                .positions
                .iter()
                .all(|p| !p.dirty_values.is_empty())),
            "rows of D at both positions in the file"
        );
        drop(pin);
        // The help step documents the rule rather than tests it (code review of item 5): a
        // help checkpoint never writes a derived file, and the entry check below accepts
        // either outcome a checkpoint can leave (kept or released), so neither assertion of
        // this step can fail.
        let files = e.checkpoint_stats().index_bytes;
        for k in 10..15 {
            put3(&e, k, 0, 0);
        }
        assert!(
            e.try_checkpoint(|| true).unwrap().is_ok(),
            "a help checkpoint ran"
        );
        assert_eq!(
            e.checkpoint_stats().index_bytes,
            files,
            "help: no index file"
        );
        for i in [two, banded] {
            let now = &e.current_manifest().derived[&RepKey::Index(i)];
            assert!(
                *now == m.derived[&RepKey::Index(i)] || *now == DerivedState::RebuildRequired,
                "help: kept or released, {now:?}"
            );
        }
        e.checkpoint().unwrap();
        persisted(&e, "regular after help");
        for k in 15..30 {
            put3(&e, k, k % 3, 1);
        }
        drop(e);
        let e = Engine::open(std::sync::Arc::new(vfs.crash(2)), cfg()).unwrap();
        let r = e.recovery_report().clone();
        assert!(r.derived_rebuilt.is_empty(), "{:?}", r.derived_rebuilt);
        for i in [two, banded] {
            assert!(
                r.derived_loaded.contains(&RepKey::Index(i)),
                "{i:?}: {:?}",
                r.derived_loaded
            );
        }
        assert!(r.replayed > 0, "the tail replayed into the loaded writers");
        attach(&e);
        check_writer(&e);
        assert!(check_superset(&e, e.visible_ts()));
    }

    fn put3(e: &EngineInner, k: i64, cat: i64, w: i64) {
        let mut tx = e.begin();
        let row = Row::new(vec![Value::Int64(k), Value::Int64(cat), Value::Int64(w)]);
        match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
            Some((rid, _)) => tx.update(T, rid, row).unwrap(),
            None => {
                tx.insert(T, row).unwrap();
            }
        }
        tx.commit().unwrap();
    }

    /// Phase 24b item 4a: a root's heap bytes are the sum of its positions', a position's
    /// count its maps as one index's did, and a published root shares its positions with
    /// the writer until the writer's next write copies them (the published one unchanged).
    #[test]
    fn root_heap_bytes_are_counted_per_position() {
        let e = engine(4);
        for k in 0..50 {
            put(&e, k, k % 5);
        }
        attach(&e);
        let pin = e.begin_read_only();
        put(&e, 1, 4);
        let root = shared(&e).rep.covered(&e.locks, e.visible_ts()).unwrap();
        let one = root.position(0).heap_bytes();
        assert!(one > 0);
        let slot = std::mem::size_of::<PositionRoot>();
        assert_eq!(root.heap_bytes(), slot + one);
        let two = IndexRoot {
            positions: vec![root.position(0).clone(), PositionRoot::default()].into(),
            lower: root.lower,
            rows: root.rows,
        };
        assert_eq!(
            two.heap_bytes(),
            2 * slot + one + PositionRoot::default().heap_bytes()
        );
        assert_eq!(IndexRoot::empty(3, Timestamp::ZERO).positions.len(), 3);
        // The published root keeps its bits after the writer's next commit.
        let before: Vec<u64> = root
            .position(0)
            .bitmaps
            .get(&Value::Int64(4))
            .unwrap()
            .iter()
            .collect();
        put(&e, 2, 4);
        let after: Vec<u64> = root
            .position(0)
            .bitmaps
            .get(&Value::Int64(4))
            .unwrap()
            .iter()
            .collect();
        assert_eq!(before, after, "a published root is never written");
        let now = shared(&e).rep.covered(&e.locks, e.visible_ts()).unwrap();
        assert!(
            now.position(0)
                .bitmaps
                .get(&Value::Int64(4))
                .unwrap()
                .contains(2)
        );
        drop(pin);
    }

    /// A banded index `i` on `cat` at `bounds` through `create_bitmap_index` (logged), attached.
    fn banded_engine(storage: crate::RowStorage, bounds: &[i64]) -> Engine {
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(5)),
            EngineConfig {
                row_storage: storage,
                stream_capacity: 8,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id"), col("cat")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        let bands = nexdb_core::Bands::new(
            DataType::Int64,
            bounds.iter().map(|b| Value::Int64(*b)).collect(),
        )
        .unwrap();
        let (i, _) = e
            .create_bitmap_index(
                "i",
                T,
                &[nexdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands),
                }],
            )
            .unwrap();
        assert_eq!(i, I);
        e
    }

    /// Phase 24b (exit 1, M5): every read site of a banded index takes the band. The build
    /// equals a band oracle (the test's own bound search); a dirty row is rechecked by band
    /// (`dirty_matches`), an own image is matched by band (`own_matches`), the facet counts
    /// and the scan paths (`lookup_by_scan`, `facets_by_scan`) count bands; a value that is
    /// not a band number of the index is `TypeMismatch`; a prune keeps exactly the bits of
    /// the bands its keep-sets hold (`row_keeps_bounded`), on every storage.
    #[test]
    fn banded_reads_and_prunes_take_the_band() {
        use crate::RowStorage;
        for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
            let e = banded_engine(storage, &[3, 7]);
            // The oracle: the number of bounds ≤ cat.
            let band = |cat: i64| [3, 7].iter().filter(|b| **b <= cat).count() as i64;
            for k in 0..12 {
                put(&e, k, k);
            }
            attach(&e);
            let oracle = |rows: &[(RowId, Row)]| {
                let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
                for (_, r) in rows {
                    let Value::Int64(c) = r.values()[1] else {
                        unreachable!()
                    };
                    *counts.entry(Value::Int64(band(c))).or_default() += 1;
                }
                counts.into_iter().collect::<Vec<_>>()
            };
            let image = with_writer(&e, |w| w.image(64));
            for (v, seqs) in &image.bitmaps {
                let Value::Int64(b) = v else { unreachable!() };
                assert_eq!(
                    seqs.iter().map(|s| band(*s as i64)).collect::<Vec<_>>(),
                    vec![*b; seqs.len()],
                    "{storage:?}: the build by band"
                );
            }
            assert_eq!(image.bitmaps.len(), 3, "{storage:?}");
            check_writer(&e);
            // A crossing (key 1: band 0 → 2) and an in-band change (key 4: 4 → 6, band 1).
            let pin = e.begin_read_only();
            put(&e, 1, 9);
            put(&e, 4, 6);
            assert_eq!(
                e.index_dirty_len(I),
                Some(1),
                "{storage:?}: only the crossing"
            );
            assert_eq!(e.index_unchanged_skips(I), Some(1), "{storage:?}");
            let tx = e.begin();
            let ids =
                |rows: Vec<(RowId, Row)>| rows.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
            let scan = tx.scan(T).unwrap();
            for b in 0..3 {
                let want: Vec<RowId> = scan
                    .iter()
                    .filter(|(_, r)| matches!(r.values()[1], Value::Int64(c) if band(c) == b))
                    .map(|(id, _)| *id)
                    .collect();
                // Key 1 is dirty with bits for bands 0 and 2: the recheck keeps it in band 2.
                assert_eq!(
                    ids(tx.index_lookup(I, &Value::Int64(b)).unwrap()),
                    want,
                    "{storage:?} band {b}"
                );
                assert_eq!(
                    ids(tx.lookup_by_scan(I, &Value::Int64(b)).unwrap()),
                    want,
                    "{storage:?}"
                );
            }
            assert_eq!(tx.facet_counts(I).unwrap(), oracle(&scan), "{storage:?}");
            drop(tx);
            // Own images: key 2 moves to band 2, key 11 to band 0, key 20 is new in band 1.
            let mut tx = e.begin();
            for (k, cat) in [(2, 8), (11, 0), (20, 5)] {
                match tx.get_by_pk(T, &[Value::Int64(k)]).unwrap() {
                    Some((rid, _)) => tx
                        .update(T, rid, Row::new(vec![Value::Int64(k), Value::Int64(cat)]))
                        .unwrap(),
                    None => {
                        tx.insert(T, Row::new(vec![Value::Int64(k), Value::Int64(cat)]))
                            .unwrap();
                    }
                }
            }
            let scan = tx.scan(T).unwrap();
            assert_eq!(
                tx.facet_counts(I).unwrap(),
                oracle(&scan),
                "{storage:?}: own"
            );
            assert_eq!(
                tx.facets_by_scan(I).unwrap(),
                oracle(&scan),
                "{storage:?}: own scan"
            );
            for b in 0..3 {
                assert_eq!(
                    ids(tx.index_lookup(I, &Value::Int64(b)).unwrap()),
                    ids(tx.lookup_by_scan(I, &Value::Int64(b)).unwrap()),
                    "{storage:?}: own band {b}"
                );
            }
            // Not a band number of the index.
            for bad in [Value::Int64(3), Value::Int64(-1), Value::text("x")] {
                assert!(
                    matches!(tx.index_lookup(I, &bad), Err(Error::TypeMismatch { .. })),
                    "{storage:?}: {bad:?}"
                );
            }
            drop(tx);
            // The prune: under the pin, key 1's band-0 bit is kept (its retained version is
            // in band 0); after the pin, it goes and key 1 leaves D.
            prune_pass(&e, pin.snapshot().read_ts, || {});
            let bits_of_1 = |e: &Engine| {
                with_writer(e, |w| {
                    w.image(64)
                        .bitmaps
                        .iter()
                        .filter(|(_, s)| s.contains(&1))
                        .map(|(v, _)| v.clone())
                        .collect::<Vec<_>>()
                })
            };
            assert_eq!(
                bits_of_1(&e),
                [Value::Int64(0), Value::Int64(2)],
                "{storage:?}"
            );
            drop(pin);
            prune_pass(&e, e.visible_ts(), || {});
            assert_eq!(bits_of_1(&e), [Value::Int64(2)], "{storage:?}");
            assert_eq!(e.index_dirty_len(I), Some(0), "{storage:?}");
            check_writer(&e);
            assert!(check_superset(&e, e.visible_ts()));
        }
    }

    /// Phase 24b (exit 1, M5: `IndexShared::default`): a column added with a default and then
    /// banded gives the rows stored before the `ADD` (short rows) the default's band.
    #[test]
    fn short_rows_take_the_default_s_band() {
        let e =
            Engine::create(std::sync::Arc::new(SimVfs::new(6)), EngineConfig::default()).unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![col("id")],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
        for k in 0..4 {
            let mut tx = e.begin();
            tx.insert(T, Row::new(vec![Value::Int64(k)])).unwrap();
            tx.commit().unwrap();
        }
        let (n, _) = e.add_column(T, col("n"), Value::Int64(7)).unwrap();
        let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(5)]).unwrap();
        e.create_bitmap_index(
            "i",
            T,
            &[nexdb_core::BitmapColumn {
                column: n,
                bands: Some(bands),
            }],
        )
        .unwrap();
        assert_eq!(
            shared(&e).default_codes[0],
            Value::Int64(1),
            "7 is in band 1"
        );
        attach(&e);
        let mut tx = e.begin();
        tx.insert(T, Row::new(vec![Value::Int64(9), Value::Int64(2)]))
            .unwrap();
        tx.commit().unwrap();
        let tx = e.begin_read_only();
        let count = |b: i64| tx.index_lookup(I, &Value::Int64(b)).unwrap().len();
        assert_eq!((count(0), count(1)), (1, 4));
        assert_eq!(
            tx.facet_counts(I).unwrap(),
            [(Value::Int64(0), 1), (Value::Int64(1), 4)]
        );
    }

    /// Phase 24 exit 1, the listed cases one by one (reference storage): a put keeping the
    /// value leaves D, the codes and `dirty_inserts` alone and counts a skip; a value change
    /// enters D; a put keeping the value of a row already in D is applied as before (no
    /// skip, the row moves in D's order); a delete and a re-insert enter D.
    #[test]
    fn unchanged_puts_leave_the_dirty_set_alone() {
        let e = engine_with(EngineConfig {
            row_storage: crate::RowStorage::Reference,
            ..EngineConfig::default()
        });
        put(&e, 1, 5);
        put(&e, 2, 6);
        attach(&e);
        let counts = |e: &Engine| {
            (
                e.index_dirty_len(I).unwrap(),
                e.index_dirty_inserts(I).unwrap(),
                e.index_unchanged_skips(I).unwrap(),
            )
        };
        let (d0, i0, s0) = counts(&e);
        assert_eq!(d0, 0, "built clean");
        put(&e, 1, 5); // same value, outside D
        assert_eq!(counts(&e), (0, i0, s0 + 1));
        check_writer(&e);
        put(&e, 1, 7); // changes
        assert_eq!(counts(&e), (1, i0 + 1, s0 + 1));
        let since = |e: &Engine| {
            with_writer(e, |w| {
                w.positions[0]
                    .dirty_since
                    .values()
                    .copied()
                    .collect::<Vec<_>>()
            })
        };
        let before = since(&e);
        let ts = put(&e, 1, 7); // same value, already in D: applied as before
        assert_eq!(counts(&e), (1, i0 + 1, s0 + 1));
        assert_eq!(since(&e), vec![ts], "moved to its newest change");
        assert_ne!(before, vec![ts]);
        delete(&e, 2);
        assert_eq!(counts(&e), (2, i0 + 2, s0 + 1));
        put(&e, 2, 6); // a re-insert (a new row) always changes
        assert_eq!(counts(&e), (3, i0 + 3, s0 + 1));
        check_writer(&e);
        assert!(check_superset(&e, e.visible_ts()));
        assert_eq!(e.index_unchanged_skips(IndexId::new(9)), None);
    }

    /// A panic in a prune install (after it removed a bit from its private root) disconnects
    /// the index like a failed apply: the engine is not poisoned, the index has an empty root
    /// and its task rebuilds it exactly.
    /// Phase 13b item 1: an authority read error in the keep-set capture ends the prune pass
    /// (`prune_read_errors`): nothing is installed, the index stays attached and exact, the
    /// engine is not poisoned, GC runs; the next pass after the fault prunes as usual.
    #[test]
    fn a_read_error_ends_an_index_prune_pass() {
        let faults = crate::testing::ReadFaults::new("t");
        let e = engine_with(EngineConfig {
            stream_capacity: 8,
            test: crate::TestHooks {
                read_faults: Some(faults.clone()),
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        put(&e, 1, 0);
        attach(&e);
        put(&e, 1, 1); // dirty: bits 0 and 1
        put(&e, 2, 2);
        let dirty = e.index_dirty_len(I).unwrap();
        assert!(dirty >= 1);
        faults.fail_reads(true);
        prune_pass(&e, e.visible_ts(), || {});
        assert_eq!(e.index_stats.prune_read_errors.load(StdRelaxed), 1);
        assert_eq!(e.index_dirty_len(I), Some(dirty), "nothing installed");
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Attached));
        e.gc();
        assert!(!e.poisoned());
        faults.fail_reads(false);
        check_superset(&e, e.visible_ts());
        prune_pass(&e, e.visible_ts(), || {});
        assert_eq!(e.index_dirty_len(I), Some(0), "settled rows left D");
        check_superset(&e, e.visible_ts());
        check_writer(&e);
    }

    #[test]
    fn a_panic_in_a_prune_install_disconnects_the_index() {
        crate::synchronous::testing::quiet_injected_panics();
        let e = engine(1_024);
        put(&e, 1, 0);
        attach(&e);
        put(&e, 1, 1); // dirty: bits 0 and 1
        with_writer(&e, |w| w.install_panic = true);
        e.gc();
        assert!(!e.poisoned());
        assert_eq!(e.index_lifecycle(I), Some(Lifecycle::Disconnected));
        assert!(matches!(&*shared(&e).rep.root.load(&e.locks), Root::Empty));
        assert_eq!(e.sync_stats.disconnects.load(StdRelaxed), 1);
        put(&e, 2, 2); // commits keep working
        assert_eq!(e.maintain(), crate::Step::Progress); // schedules the rebuild
        while shared(&e).rep.lifecycle() != Lifecycle::Attached {
            std::thread::yield_now(); // the 10 ms backoff on the system clock
            e.maintain();
        }
        check_superset(&e, e.visible_ts());
        check_writer(&e);
    }

    /// Phase 11 exit criterion 5 (index): a panic injected after the first path copy of an
    /// index apply leaves the commit durable and visible, the engine not poisoned, the authority
    /// exact; the index is `Disconnected` with an empty root (its old root freed once the last
    /// reader drops it), forced queries wait `reattach_wait` (`SimClock`) and then return
    /// `NotCovered`, the scan path answers; it is rebuilt after the backoff and answers exactly.
    #[test]
    #[allow(clippy::disallowed_methods)] // ADR 0011: a real thread blocks in the forced wait
    fn panic_injection_disconnects_and_rebuilds_the_index() {
        crate::synchronous::testing::quiet_injected_panics();
        let clock = crate::SimClock::new();
        let e = engine_with(EngineConfig {
            clock: clock.clone(),
            test: crate::TestHooks {
                inject_rep_panic: Some((RepId::Index(I), Timestamp::new(6))),
                ..crate::TestHooks::default()
            },
            ..EngineConfig::default()
        });
        put(&e, 1, 0);
        put(&e, 2, 1);
        attach(&e);
        let before = put(&e, 3, 1);
        let reader = shared(&e).rep.covered(&e.locks, before).unwrap();
        let old = std::sync::Arc::downgrade(reader.arc());
        let ts = {
            let mut tx = e.begin();
            for k in [4, 5] {
                tx.insert(T, Row::new(vec![Value::Int64(k), Value::Int64(2)]))
                    .unwrap();
            }
            tx.commit().unwrap().unwrap()
        };
        assert_eq!(ts, Timestamp::new(6), "the hooked commit");
        assert!(!e.poisoned());
        assert_eq!(e.visible_ts(), ts);
        assert_eq!(
            e.begin().scan(T).unwrap().len(),
            5,
            "the authority is exact"
        );
        let s = shared(&e);
        assert_eq!(s.rep.lifecycle(), Lifecycle::Disconnected);
        assert_eq!(
            s.rep.applied(),
            before,
            "coverage never includes the failed commit"
        );
        assert!(matches!(&*s.rep.root.load(&e.locks), Root::Empty));
        assert!(
            reader
                .position(0)
                .bitmaps
                .get(&Value::Int64(1))
                .unwrap()
                .contains(2)
        );
        assert!(old.upgrade().is_some(), "a reader finishes on its root");
        drop(reader);
        assert!(
            old.upgrade().is_none(),
            "the old root is freed with its last reader"
        );
        // A forced query waits for the re-attach until `reattach_wait` passes on the clock.
        let forced = std::thread::scope(|scope| {
            let query = scope.spawn(|| e.begin_read_only().index_lookup(I, &Value::Int64(2)));
            while !query.is_finished() {
                clock.advance(std::time::Duration::from_millis(50));
                s.rep.notify();
                std::thread::yield_now();
            }
            query.join().unwrap()
        });
        assert!(matches!(
            forced,
            Err(Error::NotCovered { coverage: None, .. })
        ));
        // The automatic planner's variants do not wait (the clock is not advanced here: a
        // wait would never end; code review of items 6 and 7, finding 5).
        let tx = e.begin_read_only();
        assert!(matches!(
            tx.try_index_lookup(I, &Value::Int64(2)),
            Err(Error::NotCovered { coverage: None, .. })
        ));
        // The scan's no-wait path (the deleted `Txn::try_index_scan` had no production caller;
        // review of items 4-6).
        assert!(matches!(
            tx.index_scan_unguarded(I, &Value::Int64(2), &[ColumnId::ZERO], false),
            Err(Error::NotCovered { coverage: None, .. })
        ));
        assert_eq!(tx.lookup_by_scan(I, &Value::Int64(2)).unwrap().len(), 2);
        drop(tx);
        // The task schedules the rebuild after the backoff (10 ms), then rebuilds.
        assert_eq!(e.maintain(), crate::Step::Progress);
        assert_eq!(s.rep.lifecycle(), Lifecycle::Registered);
        // `maintain()` also steps LSM storage (Phase 13b), which may have work of its own:
        // settle it first.
        e.maintain_storage();
        assert_eq!(e.maintain(), crate::Step::Idle, "backing off");
        clock.advance(std::time::Duration::from_millis(10));
        attach(&e);
        let tx = e.begin_read_only();
        for v in 0..3 {
            let v = Value::Int64(v);
            assert_eq!(
                tx.index_lookup(I, &v).unwrap(),
                tx.lookup_by_scan(I, &v).unwrap()
            );
        }
        assert_eq!(tx.facet_counts(I).unwrap(), tx.facets_by_scan(I).unwrap());
        drop(tx);
        check_writer(&e);
        assert_eq!(e.index_stats.builds.load(StdRelaxed), 2);
    }

    /// Phase 11 exit criterion 2 (index): a reader holding an index root does not delay 10 000
    /// commits and GC prunes (no lock is held while it reads); its root still answers its
    /// snapshot, and the `Index` lock class records root-cell holds only (no work).
    #[test]
    fn a_parked_reader_does_not_delay_commits_or_prunes() {
        let e = engine_with(EngineConfig {
            lock_stats: true,
            ..EngineConfig::default()
        });
        for k in 0..10 {
            put(&e, k, k % 3);
        }
        attach(&e);
        let pin = e.begin_read_only();
        let at = pin.snapshot().read_ts;
        let parked = shared(&e).rep.covered(&e.locks, at).unwrap();
        let expected: Vec<(Value, u64)> = parked
            .position(0)
            .bitmaps
            .iter()
            .map(|(v, b)| (v.clone(), b.len()))
            .collect();
        drop(pin);
        for i in 0..10_000 {
            put(&e, i % 10, i % 7);
            if i % 1_000 == 0 {
                e.gc();
            }
        }
        e.gc();
        assert!(
            e.sync_stats.prune_installs.load(StdRelaxed) > 0,
            "prunes installed"
        );
        let now: Vec<(Value, u64)> = parked
            .position(0)
            .bitmaps
            .iter()
            .map(|(v, b)| (v.clone(), b.len()))
            .collect();
        assert_eq!(now, expected, "the parked root is immutable");
        drop(parked);
        let index = e
            .lock_stats()
            .into_iter()
            .find(|(c, _)| *c == LockClass::Index)
            .unwrap()
            .1;
        assert!(index.count > 10_000, "root-cell holds: {}", index.count);
        assert_eq!(index.max_work, 0, "root-cell holds report no work");
    }

    /// The global bit count (code review of item 4, L4): in an index with more values than
    /// the per-row check walks ([`ROW_CHECK_VALUES`]), an extra bit of one row is caught when
    /// any later row is touched.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "total bits")]
    fn the_global_bit_count_catches_an_extra_bit_in_a_large_index() {
        let e = engine(64);
        attach(&e);
        let values = i64::try_from(ROW_CHECK_VALUES).unwrap() + 44;
        for key in 0..values {
            put(&e, key, key);
        }
        let ts = put(&e, 1, 1_000);
        with_writer(&e, |w| {
            assert!(w.root.positions[0].bitmaps.len() > ROW_CHECK_VALUES);
            assert_eq!(w.positions[0].bits, w.positions[0].expected_bits);
            // Row 0 (clean, value 0) gains a bit for value 5 behind the writer's back.
            insert_bit(
                &mut position_mut(&mut w.root.positions, 0).bitmaps,
                &Value::Int64(5),
                0,
            );
            w.positions[0].bits += 1;
            // Touching row 1 (its row check alone cannot see row 0) trips the global count.
            let m = RowMutation {
                table: T,
                row_id: RowId::new(1),
                op: MutationOp::Put(Row::new(vec![Value::Int64(1), Value::Int64(7)])),
            };
            w.apply_mutation(ts.next(), &Applied::insert(&m));
        });
    }

    /// Phase 25b exit 12 (decision-log rows 26 and 35(d)): the index half of the deleted
    /// projection test `swaps_install_under_saturation`. W = 16 unpaced writers commit 100-row
    /// updates of `t` and one writer 300-row updates (more than `work_batch` = 64 entries per
    /// commit), on the reference authority (with tiny LSM memtables the writers would mostly
    /// wait in the write stall). Under that load an index on `t.k` and one on `u.g` attach
    /// through the handover. Two churn writers then change `g` of the same 100 rows of `u` on
    /// every commit, so GC's prune installs run against commits that change the very rows they
    /// install (`prune_rows_skipped`), with committers yielding to the waiting install
    /// (maintenance priority).
    ///
    /// The progress bound counts rounds per phase, not time (spec note 19): at most 10 000
    /// `maintain()` rounds to each attach, and at most 10 000 `gc()` rounds to the first prune
    /// install, one round per newly visible commit. The deleted test's 10-s wall clock,
    /// started with the whole test, failed under machine load (row 26); a 60-s wall clock
    /// stays only as a hang guard.
    #[test]
    #[allow(clippy::disallowed_methods)] // ADR 0011: real threads and a hang guard in a test
    fn prune_installs_under_saturation() {
        const KEYS: i64 = 16 * 100 + 300;
        const ROUNDS: u32 = 10_000;
        const HANG: std::time::Duration = std::time::Duration::from_secs(60);
        let started = std::time::Instant::now();
        let e = Engine::create(
            std::sync::Arc::new(SimVfs::new(1)),
            EngineConfig {
                row_storage: crate::RowStorage::Reference,
                test: crate::TestHooks {
                    work_batch: 64,
                    ..crate::TestHooks::default()
                },
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let int = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        let table = |name: &str, value: &str| {
            e.create_table(TableDefInput {
                name: name.to_owned(),
                columns: vec![int("k"), int(value)],
                primary_key: vec![ColumnId::ZERO],
            })
            .unwrap()
            .0
        };
        let (t, u) = (table("t", "v"), table("u", "g"));
        let pair = |a: i64, b: i64| Row::new(vec![Value::Int64(a), Value::Int64(b)]);
        let mut tx = e.begin();
        for k in 0..KEYS {
            tx.insert(t, pair(k, 0)).unwrap();
        }
        let u_ids: Vec<RowId> = (0..100)
            .map(|k| tx.insert(u, pair(k, 0)).unwrap())
            .collect();
        tx.commit().unwrap();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut writers: Vec<_> = (0..17i64)
            .map(|w| {
                let (inner, done) = (e.inner.clone(), done.clone());
                std::thread::spawn(move || {
                    let keys = if w < 16 {
                        w * 100..(w + 1) * 100
                    } else {
                        1_600..KEYS
                    };
                    let mut v = 0;
                    while !done.load(StdRelaxed) {
                        let mut tx = inner.begin();
                        for k in keys.clone() {
                            if let Some((id, _)) = tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
                                tx.update(t, id, pair(k, v)).unwrap();
                            }
                        }
                        let _ = tx.commit();
                        v += 1;
                    }
                })
            })
            .collect();
        while e.visible_ts().get() < 200 {
            assert!(
                started.elapsed() < HANG,
                "hang guard: the writers did not start"
            );
            std::thread::yield_now();
        }
        // Each phase gets `ROUNDS` rounds of its own; the wall clock is a hang guard only.
        let mut rounds = Vec::new();
        let mut phase = |what: &'static str, mut round: Box<dyn FnMut() -> bool + '_>| {
            let mut n = 0u32;
            while !round() {
                n += 1;
                assert!(
                    n <= ROUNDS,
                    "{what}: no progress in {ROUNDS} rounds under saturation"
                );
                assert!(
                    started.elapsed() < HANG,
                    "hang guard: {what} after {n} rounds"
                );
                std::thread::yield_now();
            }
            rounds.push((what, n));
        };
        let (i, _) = e.create_index("i", t, ColumnId::ZERO).unwrap();
        phase(
            "attach of i",
            Box::new(|| {
                e.maintain();
                e.index_lifecycle(i) == Some(Lifecycle::Attached)
            }),
        );
        let (iu, _) = e.create_index("iu", u, ColumnId::new(1)).unwrap();
        phase(
            "attach of iu",
            Box::new(|| {
                e.maintain();
                e.index_lifecycle(iu) == Some(Lifecycle::Attached)
            }),
        );
        for w in 0..2_usize {
            let (inner, done) = (e.inner.clone(), done.clone());
            let ids = u_ids[w * 50..(w + 1) * 50].to_vec();
            writers.push(std::thread::spawn(move || {
                let mut g = 0;
                while !done.load(StdRelaxed) {
                    g += 1;
                    let mut tx = inner.begin();
                    for id in &ids {
                        tx.update_columns(u, *id, &[(ColumnId::new(1), Value::Int64(g % 7))])
                            .unwrap();
                    }
                    let _ = tx.commit();
                }
            }));
        }
        let skipped = e.index_stats.prune_rows_skipped.load(StdRelaxed);
        let installs = e.sync_stats.prune_installs.load(StdRelaxed);
        phase(
            "first prune install",
            Box::new(|| {
                // One round per newly visible commit: the count measures progress in the
                // writers' commits, not in how fast this thread can call `gc()`.
                let seen = e.visible_ts();
                e.gc();
                while e.visible_ts() == seen && started.elapsed() < HANG {
                    std::thread::yield_now();
                }
                e.sync_stats.prune_installs.load(StdRelaxed) > installs
            }),
        );
        done.store(true, StdRelaxed);
        for w in writers {
            w.join().unwrap();
        }
        let st = &e.sync_stats;
        let stat = |c: &std::sync::atomic::AtomicU64| c.load(StdRelaxed);
        eprintln!(
            "rounds {rounds:?}; attaches {}, attach retries {}, forced attaches {} (max {} \
             mutations), priority waits {}, prune installs {}, prune rows skipped under the \
             churn {}; {:?}",
            stat(&st.attaches),
            stat(&st.attach_retries),
            stat(&st.forced_attaches),
            stat(&st.max_forced_attach_mutations),
            stat(&st.priority_waits),
            stat(&st.prune_installs),
            e.index_stats.prune_rows_skipped.load(StdRelaxed) - skipped,
            started.elapsed(),
        );
        assert!(stat(&st.attaches) >= 2, "both indexes attached");
        assert_eq!(stat(&st.disconnects), 0);
        // A forced attach applies at most 4 N mutations under the commit section.
        assert!(stat(&st.max_forced_attach_mutations) <= 4 * 64);
        let tx = e.begin_read_only();
        for (index, value) in [(i, 7), (i, KEYS - 1), (iu, 3), (iu, 0)] {
            assert_eq!(
                tx.index_lookup(index, &Value::Int64(value)).unwrap(),
                tx.lookup_by_scan(index, &Value::Int64(value)).unwrap(),
                "index {index:?} at {value}"
            );
        }
    }
}

#[cfg(all(test, loom))]
#[allow(clippy::unwrap_used)]
pub(crate) mod loom_tests {
    use super::*;
    use crate::catalog::{CatalogEntry, CatalogSnapshot};
    use crate::reference::RefAuthority;
    use crate::sync::{AtomicU64, Mutex, lock};
    use nexdb_core::{CatalogVersion, ColumnDef, ColumnId, DataType, TableDef, TxnId};
    use nexdb_log::CommitRecord;

    pub(crate) const T: TableId = TableId::ZERO;

    /// Commit `ts` puts row 0 with category `cat`.
    pub(crate) fn commit(ts: u64, cat: &str) -> CommitRecord {
        CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(ts),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: T,
                row_id: RowId::new(0),
                op: MutationOp::Put(Row::new(vec![Value::Int64(0), Value::text(cat)])),
            }],
        }
    }

    /// A modelled engine around one index: the catalog snapshot (tables synchronize internally),
    /// the commit section holding the index writer (a loom mutex), `visible_ts`, and the
    /// index's shared state.
    pub(crate) struct Model {
        pub store: CatalogSnapshot,
        pub section: Mutex<IndexWriter>,
        pub visible: AtomicU64,
        pub shared: Arc<IndexShared>,
        pub locks: LockStats,
    }

    impl Model {
        /// `Txn::publish`'s order under the section: authority apply, synchronous apply (root,
        /// then `applied`), then `visible_ts`.
        pub fn commit(&self, ts: u64, cat: &str) {
            let mut writer = lock(&self.section);
            let record = commit(ts, cat);
            self.store.apply_test_commit(&record);
            let record = Record::Commit(record);
            let mut retired = Retired::default();
            let images = vec![None; 1];
            writer.apply(&record, &images, &self.locks, &mut retired);
            writer.advance(Timestamp::new(ts));
            self.visible.store(ts, Ordering::Release);
            drop(writer);
            drop(retired);
        }

        /// Phase 24b: a commit of row 0 = `row` at `ts`, in [`Self::commit`]'s order.
        pub fn commit_row(&self, ts: u64, row: Row) {
            let mut writer = lock(&self.section);
            let record = CommitRecord {
                commit_ts: Timestamp::new(ts),
                txn_id: TxnId::new(ts),
                catalog_version: CatalogVersion::new(1),
                mutations: vec![RowMutation {
                    table: T,
                    row_id: RowId::new(0),
                    op: MutationOp::Put(row),
                }],
            };
            self.store.apply_test_commit(&record);
            let record = Record::Commit(record);
            let mut retired = Retired::default();
            writer.apply(&record, &[None], &self.locks, &mut retired);
            writer.advance(Timestamp::new(ts));
            self.visible.store(ts, Ordering::Release);
            drop(writer);
            drop(retired);
        }

        /// One prune install step at `horizon`: the batch from a root, the keep-sets from the
        /// authority (no lock held), the install under the section.
        pub fn prune(&self, horizon: Timestamp) {
            let _selected = self.prune_position(0, horizon);
        }

        /// [`Self::prune`] of position `p` (Phase 24b). Returns the rows its batch selected.
        pub fn prune_position(&self, p: usize, horizon: Timestamp) -> usize {
            let batch = {
                let root = self.shared.rep.root.load(&self.locks);
                let Root::Live(root) = &*root else {
                    return 0;
                };
                select_batch(root, p, horizon, &PruneCursor::default(), 8)
            };
            if batch.is_empty() {
                return 0;
            }
            let seqs: Vec<u64> = batch.iter().map(|(_, s)| *s).collect();
            let keeps =
                row_keeps_bounded(&*self.store.table(T).gc, &self.shared, p, horizon, &seqs, 8)
                    .unwrap();
            let mut writer = lock(&self.section);
            let mut retired = Retired::default();
            let (_, done) = writer.install_prune(
                p,
                horizon,
                &batch[..keeps.examined],
                &keeps,
                PruneCursor::default(),
                8,
                PRUNE_INSTALL_CONTAINERS,
            );
            if done.changed {
                writer.publish(&self.locks, &mut retired);
            }
            drop(writer);
            drop(retired);
            batch.len()
        }

        /// Row 0's category at `ts` from the authority.
        pub fn value_at(&self, ts: Timestamp) -> Option<Value> {
            self.code_at(0, ts)
        }

        /// Row 0's code at position `p` at `ts` from the authority (Phase 24b: its band if
        /// `p` is banded).
        pub fn code_at(&self, p: usize, ts: Timestamp) -> Option<Value> {
            self.store
                .table(T)
                .reader
                .get(ts, RowId::new(0))
                .expect("the reference authority never fails a read")
                .map(|row| self.shared.row_code(p, &row).into_owned())
        }
    }

    /// Row 0 = "a" at 2; an index built and attached at 2 (`visible_ts = 2`); then the commits
    /// `(ts, cat)` of `history`, applied in order.
    pub(crate) fn setup(history: &[(u64, &str)]) -> Arc<Model> {
        let model = setup_with(
            vec![ColumnDef {
                name: "cat".to_owned(),
                data_type: DataType::Text,
                nullable: false,
            }],
            vec![nexdb_core::BitmapColumn::plain(ColumnId::new(1))],
            Row::new(vec![Value::Int64(0), Value::text("a")]),
        );
        for (ts, cat) in history {
            model.commit(*ts, cat);
        }
        model
    }

    /// Row 0 = `first` at 2 in a table of `id` and `columns`; an index of `positions` built and
    /// attached at 2 (`visible_ts = 2`).
    pub(crate) fn setup_with(
        columns: Vec<ColumnDef>,
        positions: Vec<nexdb_core::BitmapColumn>,
        first: Row,
    ) -> Arc<Model> {
        let mut all = vec![ColumnDef {
            name: "id".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        }];
        all.extend(columns);
        let table = TableDef {
            id: T,
            name: "t".to_owned(),
            columns: all,
            primary_key: vec![ColumnId::ZERO],
            storage: Default::default(),
            evolution: Default::default(),
        };
        let mut store = CatalogSnapshot::default();
        let authority = std::sync::Arc::new(crate::Table::new(
            T,
            std::sync::Arc::new(RefAuthority::new(
                table.clone(),
                Timestamp::new(1),
                0,
                std::sync::Arc::default(),
            )),
            None,
        ));
        store.add_table(
            CatalogEntry {
                commit_ts: Timestamp::new(1),
                version: CatalogVersion::new(1),
                def: table,
            },
            authority,
        );
        store.apply_test_commit(&CommitRecord {
            commit_ts: Timestamp::new(2),
            txn_id: TxnId::new(2),
            catalog_version: CatalogVersion::new(1),
            mutations: vec![RowMutation {
                table: T,
                row_id: RowId::new(0),
                op: MutationOp::Put(first.clone()),
            }],
        });
        let defaults = vec![Value::Null; positions.len()];
        let def = IndexDef {
            id: IndexId::ZERO,
            name: "i".to_owned(),
            table: T,
            kind: nexdb_core::IndexKind::Bitmap { columns: positions },
        };
        let shared = Arc::new(IndexShared::new(def, defaults));
        let locks = LockStats::default();
        let mut writer = IndexWriter::new(
            shared.clone(),
            std::sync::Arc::default(),
            T,
            u32::MAX - 1,
            Timestamp::new(2),
        );
        writer.load(0, &first);
        writer.attach(&locks, &mut Retired::default(), Timestamp::new(2));
        Arc::new(Model {
            store,
            section: Mutex::new(writer),
            visible: AtomicU64::new(2),
            shared,
            locks,
        })
    }

    /// Superset at `ts` from `root` for row 0 (its value there, `None`: absent) and exactness
    /// if row 0 is outside D.
    pub(crate) fn assert_exact_or_dirty(root: &IndexRoot, value: Option<&Value>, ts: Timestamp) {
        assert_exact_or_dirty_at(root, 0, value, ts);
    }

    /// [`assert_exact_or_dirty`] at position `p` (Phase 24b).
    pub(crate) fn assert_exact_or_dirty_at(
        root: &IndexRoot,
        p: usize,
        value: Option<&Value>,
        ts: Timestamp,
    ) {
        if let Some(v) = value {
            assert!(
                root.position(p)
                    .bitmaps
                    .get(v)
                    .is_some_and(|b| b.contains(0)),
                "row 0 = {v:?} at {ts} has no bit at position {p}"
            );
        }
        if !root.position(p).dirty.contains(0) {
            for (v, bits) in root.position(p).bitmaps.iter() {
                assert!(
                    !bits.contains(0) || Some(v) == value,
                    "clean row 0 has a bit for {v:?} at {ts} but is {value:?}"
                );
            }
        }
    }

    /// Commit (bit and D in one root) ∥ reader at a fresh snapshot: the reader is covered, and
    /// the one root it loads has row 0's bit for its value at `read_ts` and is exact if row 0
    /// is clean (port of `loom_capture_is_atomic_with_coverage`). Fails if the writer publishes
    /// the bit and D in two roots (checked by hand: a root published between the bit insert and
    /// the D insert).
    #[test]
    fn loom_index_root_capture_is_atomic() {
        loom::model(|| {
            let model = setup(&[]);
            let m = model.clone();
            let committer = loom::thread::spawn(move || m.commit(3, "b"));
            let ts = Timestamp::new(model.visible.load(Ordering::Acquire));
            let root = model
                .shared
                .rep
                .covered(&model.locks, ts)
                .unwrap_or_else(|c| panic!("fresh snapshot {ts} not covered: {c:?}"));
            assert_exact_or_dirty(&root, model.value_at(ts).as_ref(), ts);
            drop(root);
            committer.join().unwrap();
        });
    }

    /// Per-row prune at 3 (batch from a root, keep-sets at `C`, install under the section) ∥ a
    /// commit putting row 0 = "c" at 4: the superset invariant holds afterwards at every
    /// covered snapshot, and row 0 is dirty or exact (port of
    /// `loom_prune_never_removes_a_bit_set_by_a_newer_pump`). Fails without the `dirty_since ≤
    /// C` check (checked by hand: the install then removes the bit of "c").
    #[test]
    fn loom_per_row_prune_skips_rows_changed_after_capture() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let model = setup(&[(3, "b")]); // row 0 dirty: a and b, since 3
            let m = model.clone();
            let committer = loom::thread::spawn(move || m.commit(4, "c"));
            model.prune(Timestamp::new(3));
            committer.join().unwrap();
            let root = model
                .shared
                .rep
                .covered(&model.locks, Timestamp::new(4))
                .unwrap();
            for ts in [3, 4] {
                let ts = Timestamp::new(ts);
                assert_exact_or_dirty(&root, model.value_at(ts).as_ref(), ts);
            }
            assert!(
                root.position(0)
                    .bitmaps
                    .get(&Value::text("c"))
                    .is_some_and(|b| b.contains(0)),
                "the bit of the newer commit was pruned"
            );
        });
    }

    /// Phase 24 (ADR 0031): the same prune at 3 ∥ a commit at 4 that puts row 0's current
    /// value "b" again. Committed before the install, the row is in D, so the put is applied
    /// as before and the install skips the row (changed after its keep-set); committed after
    /// it, the row is clean with its exact bit, so the put is skipped. Either way the superset
    /// invariant holds and row 0 is dirty or exact at every covered snapshot, and the bit of
    /// "b" stays.
    #[test]
    fn loom_per_row_prune_with_a_same_value_commit() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let model = setup(&[(3, "b")]); // row 0 dirty: a and b, since 3
            let m = model.clone();
            let committer = loom::thread::spawn(move || m.commit(4, "b"));
            model.prune(Timestamp::new(3));
            committer.join().unwrap();
            let root = model
                .shared
                .rep
                .covered(&model.locks, Timestamp::new(4))
                .unwrap();
            for ts in [3, 4] {
                let ts = Timestamp::new(ts);
                assert_exact_or_dirty(&root, model.value_at(ts).as_ref(), ts);
            }
            assert!(
                root.position(0)
                    .bitmaps
                    .get(&Value::text("b"))
                    .is_some_and(|b| b.contains(0)),
                "the bit of the kept value was pruned"
            );
        });
    }

    /// Phase 24b (exit 7, review round 1 L5 and M5): a two-position index (`cat`, then `n`
    /// banded at `[10]`). Row 0 = ("a", 1) at 2 and ("a", 20) at 3, so row 0 is in `D_1` with
    /// both bands and outside `D_0`. The prune of position 1 at 3 ∥ a commit at 4 of ("b",
    /// 25), which changes position 0 and keeps position 1's band ∥ a reader at snapshot 2,
    /// between the old `lower` (2) and the new one (3), reading position 0. The reader either
    /// captures a root covering 2 and finds position 0 (and 1) a superset there, exact where
    /// clean, or a root whose `lower` the install raised above 2: `NotCovered`, never a wrong
    /// answer (review round 2 L1). Afterwards both positions are exact or dirty at 3 and 4,
    /// and position 0 keeps the bit of "b" (the install of position 1 never changes it).
    #[test]
    fn loom_two_positions_prune_one_while_a_commit_changes_the_other() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let bands = nexdb_core::Bands::new(DataType::Int64, vec![Value::Int64(10)]).unwrap();
            let row = |cat: &str, n: i64| {
                Row::new(vec![Value::Int64(0), Value::text(cat), Value::Int64(n)])
            };
            let model = setup_with(
                vec![
                    ColumnDef {
                        name: "cat".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "n".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                ],
                vec![
                    nexdb_core::BitmapColumn::plain(ColumnId::new(1)),
                    nexdb_core::BitmapColumn {
                        column: ColumnId::new(2),
                        bands: Some(bands),
                    },
                ],
                row("a", 1),
            );
            model.commit_row(3, row("a", 20));
            let at_two = [
                model.code_at(0, Timestamp::new(2)),
                model.code_at(1, Timestamp::new(2)),
            ];
            assert_eq!(at_two, [Some(Value::text("a")), Some(Value::Int64(0))]);
            let m = model.clone();
            let committer = loom::thread::spawn(move || m.commit_row(4, row("b", 25)));
            let m = model.clone();
            let reader = loom::thread::spawn(move || {
                let at = Timestamp::new(2);
                match m.shared.rep.covered(&m.locks, at) {
                    Ok(root) => {
                        // Only the root before the install covers 2 (the install raises
                        // `lower` to 3).
                        assert_eq!(root.lower, at, "the root before the install");
                        for (p, code) in at_two.iter().enumerate() {
                            assert_exact_or_dirty_at(&root, p, code.as_ref(), at);
                        }
                    }
                    Err(coverage) => assert!(
                        coverage.is_some_and(|c| c.lower > at),
                        "snapshot {at} not covered only above a raised lower: {coverage:?}"
                    ),
                }
            });
            let selected = model.prune_position(1, Timestamp::new(3));
            committer.join().unwrap();
            reader.join().unwrap();
            let root = model
                .shared
                .rep
                .covered(&model.locks, Timestamp::new(4))
                .unwrap();
            for ts in [3, 4] {
                let ts = Timestamp::new(ts);
                for p in 0..2 {
                    assert_exact_or_dirty_at(&root, p, model.code_at(p, ts).as_ref(), ts);
                }
            }
            assert!(
                root.position(0)
                    .bitmaps
                    .get(&Value::text("b"))
                    .is_some_and(|b| b.contains(0)),
                "position 0 lost the bit of the newer commit"
            );
            assert!(
                root.position(1)
                    .bitmaps
                    .get(&Value::Int64(1))
                    .is_some_and(|b| b.contains(0)),
                "position 1 lost the bit of its kept band"
            );
            // Review of item 4c: the keep-set at 3 is {band 1} (the version visible at 3 and
            // newer), so an install that handles row 0 removes band 0's bit. It does not when
            // commit 4 moved row 0 in D_1's order before the batch selection (nothing
            // selected) or changed it after the keep-set capture (skipped); row 0 then stays
            // in D_1. Otherwise row 0 leaves D_1 or keeps only band 1.
            let skipped = lock(&model.section)
                .stats
                .prune_rows_skipped
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0;
            let band0 = root
                .position(1)
                .bitmaps
                .get(&Value::Int64(0))
                .is_some_and(|b| b.contains(0));
            let in_d1 = root.position(1).dirty.contains(0);
            assert!(
                !band0 || skipped || selected == 0,
                "band 0's bit kept by an install that handled row 0"
            );
            assert!(!band0 || in_d1, "a row with a stale bit stays in D_1");
            assert!(!skipped || in_d1, "a skipped row stays in D_1");
            assert!(
                root.lower >= Timestamp::new(3) || selected == 0,
                "the install raised lower"
            );
        });
    }
}
