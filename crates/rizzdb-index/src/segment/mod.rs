//! Derived indexes as manifest-registered immutable `.seg` segments (`ADR-0083`).
//!
//! Shared building blocks across bitmap/facet, JSON-path, and full-text derived indexes:
//! - [`cache`]: object-safe [`cache::SegmentCache`] bridging into `rizzdb-lsm`'s `BlockCache`;
//! - [`bitmap`]: immutable `.seg` file format (`RZSEG\0\0\x01`, per-block CRC-32C, metadata + 48-byte
//!   `RZSF` footer) and block-cached reader;
//! - [`delta`]: bounded in-memory [`delta::BitmapDelta`] with exact abelian cancellation and O(1) cloning;
//! - [`merge`]: delta flush, `ADR-0083` merge policy, and uncached streaming k-way merge;
//! - [`eval`]: wait-free [`eval::BitmapSnapshot`] and MVCC-exact facet/bitmap evaluation algebra;
//! - [`json_bitmap`]: segmented dynamic JSON path bitmap index (`IndexSegmentFamily::JsonBitmap`).

use rizzdb_core::Timestamp;
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::IndexSegmentRef;

pub mod bitmap;
mod bitmap_codec;
pub mod cache;
pub(crate) mod container;
pub mod delta;
pub mod eval;
pub mod fulltext;
pub mod json_bitmap;
pub mod merge;

pub use container::{KeyBitmapBlock, verify_segment_envelope, wire};

/// Snapshot of metadata fields for a [`SegmentDelta`].
#[derive(Clone, Copy, Debug)]
pub struct SegmentDeltaMeta {
    /// Whether the delta has no buffered mutations.
    pub is_empty: bool,
    /// Approximate heap footprint in bytes.
    pub approx_bytes: u64,
    /// Minimum commit timestamp present in the delta, or `None` if empty.
    pub min_ts: Option<Timestamp>,
    /// Maximum commit timestamp present in the delta.
    pub max_ts: Timestamp,
    /// Whether this delta has no deletions and can be flushed directly as a base segment.
    pub can_flush_as_base: bool,
}

/// Common lifecycle and memory-accounting interface for in-memory `.seg` deltas across
/// derived-index families (`docs/internals/indexes-and-segments.md`, `ADR-0083`).
pub trait SegmentDelta: Clone + Send + Sync + 'static {
    /// Per-row mutation applied to this delta.
    type RowChange: Clone + Send + Sync + 'static;

    /// Returns the delta's summary metadata.
    fn delta_meta(&self) -> SegmentDeltaMeta;
    /// Applies a batch of row changes committed at `commit_ts`.
    fn apply_row_changes(&mut self, commit_ts: Timestamp, changes: &[Self::RowChange]);
    /// Prunes MVCC dirty markers at or below `horizon`; returns `true` if any were removed.
    fn prune_horizon(&mut self, horizon: Timestamp) -> bool;

    /// Whether the delta has no buffered mutations.
    #[inline]
    fn is_empty(&self) -> bool {
        self.delta_meta().is_empty
    }
    /// Approximate heap footprint in bytes.
    #[inline]
    fn approx_bytes(&self) -> u64 {
        self.delta_meta().approx_bytes
    }
    /// Minimum commit timestamp present in the delta, or `None` if empty.
    #[inline]
    fn min_ts(&self) -> Option<Timestamp> {
        self.delta_meta().min_ts
    }
    /// Maximum commit timestamp present in the delta.
    #[inline]
    fn max_ts(&self) -> Timestamp {
        self.delta_meta().max_ts
    }
    /// Whether this delta has no deletions and can be flushed directly as a base segment.
    #[inline]
    fn can_flush_as_base(&self) -> bool {
        self.delta_meta().can_flush_as_base
    }
}

/// O(1) snapshot of reference and timestamp metadata for a [`SegmentReader`].
#[derive(Clone, Copy, Debug)]
pub struct SegmentReaderInfo {
    /// Manifest segment reference for this reader.
    pub seg_ref: IndexSegmentRef,
    /// Lower snapshot timestamp covered by this segment.
    pub lower_ts: Timestamp,
    /// Minimum commit timestamp stored in this segment.
    pub min_ts: Timestamp,
}

/// Common metadata and retirement interface for immutable `.seg` segment readers across
/// derived-index families (`docs/internals/indexes-and-segments.md`, `ADR-0083`).
pub trait SegmentReader: Send + Sync + 'static {
    /// Returns this reader's O(1) segment reference and timestamp metadata.
    fn reader_info(&self) -> SegmentReaderInfo;
    /// Approximate resident metadata heap footprint in bytes (may walk directories).
    fn metadata_bytes(&self) -> u64;
    /// Registers deferred file retirement on drop.
    fn defer_retire(&self, queue: RetireQueue);

    /// Manifest segment reference for this reader.
    #[inline]
    fn segment_ref(&self) -> IndexSegmentRef {
        self.reader_info().seg_ref
    }
    /// Manifest file ID backing this reader.
    #[inline]
    fn file_id(&self) -> FileId {
        self.reader_info().seg_ref.file.id
    }
    /// Lower snapshot timestamp covered by this segment.
    #[inline]
    fn lower_ts(&self) -> Timestamp {
        self.reader_info().lower_ts
    }
    /// Minimum commit timestamp stored in this segment.
    #[inline]
    fn min_ts(&self) -> Timestamp {
        self.reader_info().min_ts
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
