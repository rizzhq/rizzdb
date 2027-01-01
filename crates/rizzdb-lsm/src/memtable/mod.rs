//! The delta log of RizzDB (docs/internals/mvcc-and-transactions.md): a chunked append-only log of row versions with its
//! single writer, immutable roots, sorted runs and arenas, serving as the memtable of every LSM
//! table (ADR-0014 amendment 2; the resident column projections are retired, ADR-0035).

#[cfg(feature = "testing")]
mod delta;
mod log;
mod runs;
mod schema;
pub(crate) mod sync;
mod view;

pub use log::{Arena, ArenaWriter, CHUNK_ENTRIES, DeltaWriter, SealStats};
pub use runs::{MergedRun, RunMergePolicy, SortedRun};
pub use schema::MemSchema;
pub use sync::SetOnce;
pub use view::{DeltaCursor, DeltaRoot};

/// Test-oracle delta store for the delta log. Test-only: compiled with the `testing` feature.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub mod oracle {
    pub use crate::memtable::delta::{DeltaStore, DeltaVersion, PruneProgress};
}
