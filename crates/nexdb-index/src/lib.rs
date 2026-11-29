//! Secondary indexes of NexDB, below the engine (`nexdb-txn`; ADR 0041 decisions 2 and 3):
//! the persistent structures ([`pmap`], [`pbitmap`]), the published roots and the
//! representation contract ([`rep`]), an index's root, value codes and shared state
//! ([`root`], [`codes`], [`shared`]), the index file ([`mod@file`]) and the checkpoint decisions
//! for persisted representations ([`persist`]). It names no engine type and does not depend
//! on `nexdb-lsm`; only `nexdb-txn` depends on it (`scripts/check-disallowed.sh`).

pub mod codes;
pub mod file;
pub mod pbitmap;
pub mod persist;
pub mod pmap;
pub mod rep;
pub mod root;
pub mod shared;
