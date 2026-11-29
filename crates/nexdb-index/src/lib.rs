//! Secondary indexes of NexDB, below the engine (`nexdb-txn`; ADR 0041 decisions 2 and 3):
//! the persistent structures ([`pmap`], [`pbitmap`]), the published roots and the
//! representation contract ([`rep`]), an index's root, value codes and shared state
//! ([`root`], [`codes`], [`shared`]), the index file ([`mod@file`]) and the checkpoint decisions
//! for persisted representations ([`persist`]). It names no engine type and does not depend
//! on `nexdb-lsm`; only `nexdb-txn` depends on it (`scripts/check-disallowed.sh`).

pub mod attach;
pub mod check;
pub mod codes;
pub mod file;
pub mod keep;
pub mod pbitmap;
pub mod persist;
pub mod pmap;
pub mod recovery;
pub mod rep;
pub mod root;
pub mod shared;
pub mod source;
pub mod sync_rep;
/// A test-only representation: per commit, the `(commit_ts, row sequence)` of every mutation
/// of one table, in the order applied (Phase 11 spec, item 5a's test-only `SyncWriter`).
/// Phase 29c (I3): behind the `testing` feature, as the index crate's `testing` module.
#[cfg(feature = "testing")]
#[cfg_attr(not(test), allow(dead_code))] // tests and the loom models
pub mod testing;
pub mod writer;

#[cfg(all(test, not(loom)))]
mod file_tests;
