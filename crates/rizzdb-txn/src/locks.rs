//! Lock instrumentation (ADR-0019), defined in `rizzdb_base::locks` since Phase 29c (ADR-0041
//! decision 1). This module keeps the public path of the items the crates above name; the
//! commit-section functions and the timed lock helpers are not re-exported (ADR-0041
//! decision 8).

pub use rizzdb_base::locks::{BUCKETS, LockClass, LockStats, LockStatsSnapshot, WORK_BOUND, rank};
