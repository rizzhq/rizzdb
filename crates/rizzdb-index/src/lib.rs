//! Secondary indexes of RizzDB, below the engine (`rizzdb-txn`; ADR-0041 decisions 2 and 3):
//!
//! - the persistent structures of bitmap indexes ([`pmap`], [`pbitmap`]);
//! - the published roots and the representation contract ([`rep`]);
//! - the synchronous framework ([`sync_rep`]: `SyncWriter`, `SyncReps` and the apply under
//!   `catch_unwind`, `SyncStats`) and the handover's catch-up and attach ([`attach`]);
//! - the bitmap index: its root, value codes and shared state ([`root`], [`codes`],
//!   [`shared`]), its writer with the prune install step ([`writer`]), keep sets ([`keep`])
//!   and the row-source contract the engine implements ([`source`]);
//! - the index file ([`mod@file`]), the checkpoint decisions for persisted representations
//!   ([`persist`]) and their loading at recovery ([`recovery`]);
//! - the facet request types and their set algebra ([`facets`]);
//! - the ordered-index key encoding, bookkeeping and deltas ([`ordered`]);
//! - gated images and rule checks ([`check`]) and test support (`testing`, behind the
//!   `testing` feature).
//!
//! It names no engine type and does not depend on `rizzdb-lsm`; only `rizzdb-txn` depends on it
//! (`cargo xtask check-disallowed`). The engine keeps the glue (ADR-0041 decision 4): the prune
//! pass, the handover state machine, the transaction's index and facet reads and the online
//! ordered-index build.

pub mod attach;

/// The full-text match set type, re-exported for the crates above.
pub use roaring::RoaringBitmap;
pub mod check;
pub mod codes;
pub mod facets;
pub mod file;
pub mod fts;
pub mod json_bitmap;
pub mod keep;
pub mod ordered;
pub mod pbitmap;
pub mod persist;
pub mod pmap;
pub mod recovery;
pub mod rep;
pub mod root;
pub mod shared;
pub mod source;
pub mod sync_rep;
/// **Test support**: the test writer and the decode fixture (the module's own doc).
#[cfg(feature = "testing")]
pub mod testing;
pub mod writer;

#[cfg(all(test, not(loom)))]
mod file_tests;
