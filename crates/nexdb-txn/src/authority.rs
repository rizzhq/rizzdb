//! The authority interface (ADR 0013; Phase 8 spec, "The trait"): every table has exactly one
//! authoritative representation, and every authoritative read and write goes through this trait.
//!
//! Rules (README invariants 1, 4, 5): an authority holds committed data only (transactions
//! overlay their own writes), identifies rows by `RowId`, answers reads only for snapshots
//! inside [`Authority::coverage`], and receives every commit in dense commit order (an empty
//! slice for commits that do not touch its table), so its `applied_through` always equals the
//! last published commit. All methods take `&self`; implementations synchronize internally,
//! and an authority lock is never held together with a projection or index lock.
//!
//! Lock-hold invariant (ADR 0019, Phase 10): every read holds the authority lock for a bounded
//! number of items (a row chain, or a key's `RowId`); scans are chunked, releasing the lock
//! between chunks. Chunked reads are consistent: the reader's pin keeps `ts` at or above the
//! version horizon, apply never changes versions at or below `ts`, and GC keeps the version
//! visible at any horizon at or below `ts`. The commit section never calls a read method
//! (asserted in debug builds; Phase 10 spec, "Key uniqueness outside the commit section").

use std::collections::BTreeSet;

use nexdb_core::{ColumnId, KeyRange, Row, RowChunk, RowId, SnapshotInterval, Timestamp, Value};
use nexdb_log::RowMutation;

use crate::locks::WORK_BOUND;
use crate::store::PruneStep;

/// Every row visible at `ts`, in `RowId` order, read in chunks of at most `batch` row chains
/// per authority lock hold.
pub(crate) fn scan_in_chunks(
    authority: &(impl Authority + ?Sized),
    ts: Timestamp,
    batch: usize,
) -> Vec<(RowId, Row)> {
    let mut rows = Vec::new();
    let mut after = None;
    loop {
        let chunk = authority.scan_chunk(ts, after, batch);
        rows.extend(chunk.rows.into_iter().map(|(id, _, row)| (id, row)));
        match chunk.resume_after {
            Some(id) => after = Some(id),
            None => return rows,
        }
    }
}

/// The values one column takes among a row's retained versions at a horizon (an index
/// keep-set, [`Authority::retained_values`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedValues {
    /// The distinct values of the column among the retained versions that are rows.
    pub values: BTreeSet<Value>,
    /// The column's value in the latest version (`None`: a tombstone).
    pub latest: Option<Value>,
    /// The only retained version is the one visible at the horizon.
    pub settled: bool,
}

/// What [`Authority::retained_values`] found for a prefix of the requested rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedBatch {
    /// The `applied_through` the values reflect.
    pub applied_through: Timestamp,
    /// The authority's prune point at the capture (its coverage lower bound): chains may be
    /// shortened up to it, so the values are never interpreted below it (Phase 11 spec,
    /// "Per-row prune at `H`").
    pub pruned_at: Timestamp,
    /// The length of the examined prefix of the requested rows (at least 1 if any were
    /// requested); the caller continues after it.
    pub examined: usize,
    /// Per examined row the authority still holds: its values, or `None` if its retained chain
    /// was too long to walk in the hold.
    pub rows: Vec<(RowId, Option<RetainedValues>)>,
}

/// The cost of one row in [`Authority::retained_values`]: `len` retained versions walked
/// (at least 1). `None`: the row ends the prefix (it is not the first and would exceed
/// `max`). A first row longer than [`WORK_BOUND`] costs 1 and is reported as not walked.
pub(crate) fn retained_cost(examined: usize, work: usize, len: usize, max: usize) -> Option<usize> {
    let cost = len.max(1);
    if examined > 0 && work.saturating_add(cost) > max {
        None
    } else if len > WORK_BOUND {
        Some(1)
    } else {
        Some(cost)
    }
}

/// Asserts (debug builds) that the commit section does not read an authority (Phase 10 spec).
pub(crate) fn assert_outside_commit_section() {
    debug_assert!(
        !crate::locks::in_commit_section(),
        "engine bug: the commit section read an authority"
    );
}

/// One table's authoritative rows (ADR 0013), in its Phase 10 shape.
pub trait Authority: Send + Sync {
    /// `[lower, applied_through]`; `lower` never above the GC horizon (ADR 0017).
    fn coverage(&self) -> SnapshotInterval;
    /// Allocates the next `RowId.sequence`; a sequence is never reused (invariant 4).
    fn allocate_sequence(&self) -> u64;
    /// Whether the authority applies updates and deletes; when it does not, `Txn::update` and
    /// `Txn::delete` fail with `Error::Unsupported` at operation time.
    fn supports_updates(&self) -> bool;
    /// Applies one table's mutations of a commit (possibly none), in commit order, and
    /// advances `applied_through` to `commit_ts`. Infallible.
    fn apply(&self, commit_ts: Timestamp, mutations: &[&RowMutation]);
    /// The row `id` visible at a covered snapshot `ts`.
    fn get(&self, ts: Timestamp, id: RowId) -> Option<Row>;
    /// The row holding `key` visible at a covered snapshot `ts`.
    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Option<(RowId, Row)>;
    /// The row holding `key` visible at covered snapshot `ts` (uniqueness at insert time,
    /// without cloning the row).
    fn key_owner(&self, ts: Timestamp, key: &Value) -> Option<RowId>;
    /// Walks at most `max` row chains after `after` (in `RowId` order) under one lock hold
    /// (`max` items) and returns the rows visible at covered snapshot `ts`.
    fn scan_chunk(&self, ts: Timestamp, after: Option<RowId>, max: usize) -> RowChunk;
    /// Every row visible at a covered snapshot `ts`, in `RowId` order: [`Authority::scan_chunk`]
    /// in chunks of [`WORK_BOUND`], releasing the lock between chunks.
    fn scan(&self, ts: Timestamp) -> Vec<(RowId, Row)> {
        scan_in_chunks(self, ts, WORK_BOUND)
    }
    /// Rows visible at a covered snapshot `ts` with key in a non-empty `range`, in key order.
    /// Chunked internally: at most the authority's batch of keys walked per hold, resumed
    /// after the last key.
    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Vec<(RowId, Row)>;
    /// One GC step at `horizon` (ADR 0006, Phase 10 incremental GC): raises the coverage
    /// lower bound to `horizon`, then processes at most `max` change-list entries at or below
    /// it under one lock hold, reclaiming versions no snapshot at or above `horizon` can see.
    /// `more`: entries at or below `horizon` remain. Steps until `more` is false equal P0's
    /// full prune at `horizon`.
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep;
    /// ADR 0017 retained bytes between the horizons (`version <= conflict`): the encoded
    /// sizes of the versions a prune at `conflict` would remove but a prune at `version`
    /// keeps. O(log n).
    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64;
    /// Encoded bytes of the latest version of every live row (the retention budget's live
    /// data size).
    fn live_bytes(&self) -> u64;

    /// The values of `column` among the retained versions at `horizon` (the version visible at
    /// `horizon` and all newer ones) of a prefix of `rows`, with the `applied_through` they
    /// reflect, under one lock hold. For per-row index prunes (Phase 10 spec, "Incremental
    /// representation prunes"). Work: the versions walked, at least 1 per row; the prefix
    /// ends before the row that would take the work above `max`, but always contains the
    /// first row. A row whose retained chain is longer than [`WORK_BOUND`] is not walked
    /// (`None`, 1 item): the caller leaves it alone. Rows the authority no longer holds are
    /// omitted from [`RetainedBatch::rows`] (1 item each). No row is cloned (review of items
    /// 6b–10, finding 5).
    fn retained_values(
        &self,
        horizon: Timestamp,
        column: ColumnId,
        rows: &[RowId],
        max: usize,
    ) -> RetainedBatch;

    // Transitional (replaced in the phase named).

    /// Adds one version per live row at recovery; then [`Authority::finish_recovery`]
    /// (Phase 13 component recovery replaces both).
    fn restore(&self, id: RowId, commit_ts: Timestamp, row: Row);
    /// Sets coverage to `[visible_ts, visible_ts]` after recovery.
    fn finish_recovery(&self, visible_ts: Timestamp);
    /// The latest committed version of every live row with its commit timestamp, in `RowId`
    /// order, read in chunks at `applied_through`. Unpinned: only for an authority no commit
    /// or GC step changes meanwhile (unit tests); the engine's `latest_versions` reads from a
    /// pin instead (review finding 3).
    fn latest(&self) -> Vec<(RowId, Timestamp, Row)> {
        let ts = self.coverage().upper;
        let mut rows = Vec::new();
        let mut after = None;
        loop {
            let chunk = self.scan_chunk(ts, after, WORK_BOUND);
            rows.extend(chunk.rows);
            match chunk.resume_after {
                Some(id) => after = Some(id),
                None => return rows,
            }
        }
    }
    /// Number of versions held (tests and measurements; an O(1) counter).
    fn version_count(&self) -> usize;
    /// Number of keys in the key index (tests and measurements; O(1)).
    fn key_count(&self) -> usize;
    /// P0's `changed_after`: whether row `id` has a version committed after `ts`; `None` if
    /// the authority cannot answer it. Kept for the debug cross-check of the recent-change
    /// table (ADR 0017), removed when the reference stops being production code (Phase 13).
    fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        let _ = (id, ts);
        None
    }
    /// P0's `key_changed_after`: whether any row that held `key` has a version committed after
    /// `ts`; `None` if the authority cannot answer it. As [`Authority::changed_after`].
    fn key_changed_after(&self, key: &Value, ts: Timestamp) -> Option<bool> {
        let _ = (key, ts);
        None
    }
}
