//! Representation ids and the rules every physical representation follows (Phase 3 spec, "The
//! shared contract").
//!
//! Rules (README invariants 1, 5, 6): a representation holds committed data only (transactions
//! apply their own overlay on top), identifies rows by `RowId`, answers reads only for
//! timestamps inside `coverage(table)` (otherwise `Error::NotCovered`), and receives records in
//! dense commit order, so its coverage is a contiguous prefix.

/// Phase 29c: defined in `nexdb_index::rep`; this module keeps the public path.
pub use nexdb_index::rep::RepId;
