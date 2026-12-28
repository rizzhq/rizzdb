//! Secondary indexes of RizzDB, below the engine (`rizzdb-txn`; ADR-0041, ADR-0083):
//!
//! - persistent maps and Roaring bitmaps ([`pmap`], [`pbitmap`]);
//! - manifest-registered immutable `.seg` derived index segments ([`segment`]: bitmap/facet,
//!   JSON path bitmap, and 64-bit full-text indexes, sharing the engine's `BlockCache` via
//!   [`segment::cache::SegmentCache`]);
//! - shared full-text tokenization, Damerau-Levenshtein automaton, and pre-tokenized document
//!   deltas ([`fts`]);
//! - facet request types and validated plans ([`facets`]) and the row-source contract ([`source`]);
//! - ordered-index key encoding, bookkeeping, and deltas ([`ordered`]);
//! - representation identifiers, lifecycle states, and run-wide counters ([`rep`]).
//!
//! It names no engine type and does not depend on `rizzdb-lsm`; only `rizzdb-txn` depends on it
//! (`cargo xtask check-disallowed`).

/// The 32-bit Roaring bitmap type, re-exported for crates above.
pub use roaring::RoaringBitmap;
pub use tracked_roaring::{
    TrackedRoaring, roaring_heap_bytes, validate_and_deserialize_roaring_metered,
    validate_roaring_and_estimate_heap,
};

pub mod facets;
pub mod fts;
pub mod ordered;
pub mod pbitmap;
pub mod pmap;
pub mod rep;
pub mod segment;
pub mod source;
pub mod tracked_roaring;
#[cfg(kani)]
mod verify_kani;
