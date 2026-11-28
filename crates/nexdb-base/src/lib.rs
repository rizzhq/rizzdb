//! The concurrency foundation below NexDB's engine (`nexdb-txn`) and its indexes (ADR 0041
//! decision 1): the loom switch ([`sync`]), lock classes, statistics, rank checks and the
//! commit-section flag ([`locks`]), the clock seam ([`clock`]), the published-root cell
//! ([`cell`]) and the commit stream ([`stream`]). Only `nexdb-txn` and the index crate depend
//! on it (ADR 0041 decision 2, `scripts/check-disallowed.sh`).

pub mod cell;
pub mod clock;
pub mod locks;
pub mod stream;
pub mod sync;
