//! Column projections for NexDB (ADR 0007): immutable segments with encodings and zone maps,
//! a delta store of newer versions, and merge-on-read by `RowId`.

pub mod delta;
pub mod segment;

pub use delta::{DeltaStore, Overlay, PruneProgress, ScanStats};
pub use segment::{BLOCK_ROWS, BlockFilter, Segment, ZoneMap};
