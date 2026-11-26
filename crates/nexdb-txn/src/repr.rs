//! Representation ids and the rules every physical representation follows (Phase 3 spec, "The
//! shared contract").
//!
//! Rules (README invariants 1, 5, 6): a representation holds committed data only (transactions
//! apply their own overlay on top), identifies rows by `RowId`, answers reads only for
//! timestamps inside `coverage(table)` (otherwise `Error::NotCovered`), and receives records in
//! dense commit order, so its coverage is a contiguous prefix.

use nexdb_core::IndexId;

/// An asynchronous representation, the unit of maintenance (Phase 10 spec, F4: one task per
/// representation). Phase 25b (ADR 0035 decision 4): bitmap indexes are the only synchronous
/// representations; the projection variant is deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RepId {
    /// A bitmap index.
    Index(IndexId),
}
