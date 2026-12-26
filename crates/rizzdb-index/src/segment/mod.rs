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

pub mod bitmap;
pub mod cache;
pub(crate) mod container;
pub mod delta;
pub mod eval;
pub mod fulltext;
pub mod json_bitmap;
pub mod merge;

#[cfg(all(test, not(loom)))]
mod tests;
