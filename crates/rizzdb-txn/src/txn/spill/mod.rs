//! Private disk-backed spilled write set for large transactions (`ADR-0081`).
//!
//! When a transaction's in-memory write set exceeds `EngineConfig::write_set_spill_bytes`, its
//! sorted `(TableId, RowId) -> WriteOp` map and `own_keys` map are flushed to private sorted
//! block files (`txn-spill-<txn_id:016x>-<seq:08x>.tmp`) on the engine's [`Vfs`]. Reads inside
//! the transaction merge in-memory writes and private runs newest-first. More than
//! [`MAX_SPILL_RUNS`] runs are merged into one. Dropping [`SpilledWriteSet`] deletes all private
//! files, and crash recovery deletes any leftovers via `is_txn_spill_name`.

mod frame;
#[cfg(feature = "testing")]
mod fuzz;
mod query_buffers;
mod runs;
#[cfg(test)]
mod tests;
mod write_set;

#[cfg(feature = "testing")]
pub(crate) use fuzz::{fuzz_spill_bytes_inner, seed_corpus_spill_inner};
pub use query_buffers::{
    IdSpillBuffer, OwnedSpillReader, RowSpillBuffer, SpillFile, SpillReader, SpillSegment,
};
pub(crate) use runs::MergedWriteIter;
pub(crate) use write_set::SpilledWriteSet;

/// Target uncompressed block size for private spill runs (64 KiB).
const SPILL_BLOCK_BYTES: usize = 64 * 1024;

/// Maximum private runs kept before merging into a single sorted run (`ADR-0081`).
const MAX_SPILL_RUNS: usize = 8;
