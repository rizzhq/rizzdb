//! Secondary indexes of NexDB, below the engine (`nexdb-txn`; ADR 0041 decisions 2 and 3):
//! the persistent structures ([`pmap`], [`pbitmap`]). It names no engine type and does not
//! depend on `nexdb-lsm`; only `nexdb-txn` depends on it (`scripts/check-disallowed.sh`).

pub mod pbitmap;
pub mod pmap;
