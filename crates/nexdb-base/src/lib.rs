//! The concurrency foundation below NexDB's engine (`nexdb-txn`) and its indexes (ADR 0041
//! decision 1): the loom switch ([`sync`]) and the clock seam ([`clock`]). Only `nexdb-txn`
//! and the index crate depend on it (ADR 0041 decision 2, `scripts/check-disallowed.sh`).

pub mod clock;
pub mod sync;
