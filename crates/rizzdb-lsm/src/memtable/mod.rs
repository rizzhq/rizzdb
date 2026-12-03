//! The delta log of RizzDB (ADR-0016, Phase 11): a chunked append-only log of row versions
//! with its single writer, immutable roots, sorted runs and arenas, the memtable of every LSM
//! table (ADR-0014 amendment 2). Since Phase 25b it holds nothing else: the resident column
//! projections it was built for are retired (ADR-0035).

#[cfg(feature = "testing")]
mod delta;
mod log;
mod runs;
mod schema;
mod sync;
mod view;

pub use log::{Arena, ArenaWriter, CHUNK_ENTRIES, DeltaWriter, SealStats};
pub use runs::{MergedRun, RunMergePolicy, SortedRun};
pub use schema::MemSchema;
pub use sync::SetOnce;
pub use view::{DeltaCursor, DeltaRoot};

/// The P0 delta store, kept as the test oracle of the delta log (Phase 11 spec, "Delta log").
/// Test-only: compiled with the `testing` feature (Phase 29a).
#[cfg(feature = "testing")]
#[doc(hidden)]
pub mod oracle {
    pub use crate::memtable::delta::{DeltaStore, DeltaVersion, PruneProgress};
}
