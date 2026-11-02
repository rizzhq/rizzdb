//! The authority interface (ADR 0013; Phase 8 spec, "The trait"): every table has exactly one
//! authoritative representation, and every authoritative read and write goes through this trait.
//!
//! Rules (README invariants 1, 4, 5): an authority holds committed data only (transactions
//! overlay their own writes), identifies rows by `RowId`, answers reads only for snapshots
//! inside [`Authority::coverage`], and receives every commit in dense commit order (an empty
//! slice for commits that do not touch its table), so its `applied_through` always equals the
//! last published commit. All methods take `&self`; implementations synchronize internally,
//! and an authority lock is never held together with a projection or index lock.

use nexdb_core::{KeyRange, Row, RowId, SnapshotInterval, Timestamp, Value};
use nexdb_log::RowMutation;

use crate::store::GcStats;

/// One table's authoritative rows (ADR 0013), in its Phase 8 shape.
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
    /// Every row visible at a covered snapshot `ts`, in `RowId` order.
    fn scan(&self, ts: Timestamp) -> Vec<(RowId, Row)>;
    /// Rows visible at a covered snapshot `ts` with key in a non-empty `range`, in key order.
    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Vec<(RowId, Row)>;
    /// Reclaims versions no snapshot at or above `horizon` can see (ADR 0006) and raises the
    /// coverage lower bound to `horizon`.
    fn prune(&self, horizon: Timestamp) -> GcStats;

    // Transitional (replaced in the phase named).

    /// Each row's retained versions at `horizon` (the version visible at `horizon`, then all
    /// newer ones, oldest first; `None` is a tombstone), with the `applied_through` they
    /// reflect, captured under one lock hold. For index keep-sets; Phase 11 replaces it with a
    /// per-row prune.
    #[allow(clippy::type_complexity)]
    fn retained_at(
        &self,
        horizon: Timestamp,
    ) -> (Timestamp, Vec<(RowId, Vec<(Timestamp, Option<Row>)>)>);
    /// Adds one version per live row at recovery; then [`Authority::finish_recovery`]
    /// (Phase 13 component recovery replaces both).
    fn restore(&self, id: RowId, commit_ts: Timestamp, row: Row);
    /// Sets coverage to `[visible_ts, visible_ts]` after recovery.
    fn finish_recovery(&self, visible_ts: Timestamp);
    /// The latest committed version of every live row with its commit timestamp, in `RowId`
    /// order (tests and measurements).
    fn latest(&self) -> Vec<(RowId, Timestamp, Row)>;
    /// Number of versions held (tests and measurements).
    fn version_count(&self) -> usize;
    /// Number of keys in the key index (tests and measurements).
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
