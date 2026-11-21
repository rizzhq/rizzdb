//! The contract every physical representation shares (Phase 3 spec, "The shared contract").
//!
//! Rules (README invariants 1, 5, 6): a representation holds committed data only (transactions
//! apply their own overlay on top), identifies rows by `RowId`, answers reads only for
//! timestamps inside `coverage(table)` (otherwise `Error::NotCovered`), and receives records in
//! dense commit order, so its coverage is a contiguous prefix.

use nexdb_core::{IndexId, SnapshotInterval, TableId, Timestamp};
use nexdb_log::Record;

/// What derived representations (bitmap indexes) have in common. A
/// table's authoritative rows follow the same rules through the table traits ([`crate::TableReader`], Phase 8, ADR 0024).
pub trait Representation {
    /// Snapshots this representation can answer for `table`; `None` if it does not hold it.
    fn coverage(&self, table: TableId) -> Option<SnapshotInterval>;
    /// Applies one published record (commit or DDL) in commit order; advances the upper bound.
    fn apply(&mut self, record: &Record);
    /// Reclaims state no snapshot at or above `horizon` needs; raises the lower bound.
    fn prune(&mut self, horizon: Timestamp);
}

/// An asynchronous representation, the unit of maintenance (Phase 10 spec, F4: one task per
/// representation). Phase 25b (ADR 0035 decision 4): bitmap indexes are the only synchronous
/// representations; the projection variant is deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RepId {
    /// A bitmap index.
    Index(IndexId),
}
