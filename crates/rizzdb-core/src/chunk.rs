//! Bounded slices of a table: readers and checkpoints walk a table chunk by chunk, so no lock
//! is held for more than a bounded number of rows (ADR-0019).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::{Row, RowId, Timestamp};

/// A bounded slice of a table at a snapshot, in `RowId` order: each live row with the
/// `commit_ts` of its visible version. `resume_after: None` means the scan is complete;
/// otherwise the next chunk starts after that `RowId`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowChunk {
    /// Live rows of the chunk with the commit timestamp of their visible version.
    pub rows: Vec<(RowId, Timestamp, Row)>,
    /// Where the next chunk starts (exclusive), or `None` at the end of the table.
    pub resume_after: Option<RowId>,
}
