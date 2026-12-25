//! ADR-0028: re-exports [`CountingAlloc`] from `rizzdb-core::memory::alloc` (the sole audited
//! `unsafe` allocator module in the workspace) for `rizzdb-memory` and the resource oracle
//! (`ADR-0085`).

pub use rizzdb_core::memory::CountingAlloc;
