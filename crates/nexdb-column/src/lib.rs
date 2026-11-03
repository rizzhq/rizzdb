//! Column projections for NexDB (ADR 0007): immutable segments with encodings and zone maps,
//! a chunked append-only delta log of newer versions (ADR 0016, Phase 11), and merge-on-read
//! by `RowId`.

mod delta;
pub mod generation;
mod log;
mod merge;
mod runs;
pub mod segment;
mod sync;
mod view;

pub use generation::{GenerationBuild, Stale, SwapKind};
pub use log::{CHUNK_ENTRIES, DeltaWriter, SealStats};
pub use merge::{Overlay, ScanStats};
pub use runs::{MergedRun, RunMergePolicy, SortedRun};
pub use segment::{BLOCK_ROWS, BlockFilter, Segment, ZoneMap};
pub use view::DeltaRoot;

/// The P0 delta store, kept as the test oracle of the delta log (Phase 11 spec, "Delta log").
#[doc(hidden)]
pub mod oracle {
    pub use crate::delta::{DeltaStore, DeltaVersion, PruneProgress};
}

// Until projections switch to the delta log (Phase 11, item 6), `nexdb-txn` still uses the P0
// delta store from the crate root.
#[doc(hidden)]
pub use delta::{DeltaStore, PruneProgress};
