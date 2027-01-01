//! docs/internals/memory-and-io.md: re-exports [`CountingAlloc`] from `rizzdb-core::memory::alloc` (the sole audited
//! `unsafe` allocator module in the workspace) for `rizzdb-memory` and the resource oracle
//! (`docs/internals/testing.md`).

pub use rizzdb_core::memory::CountingAlloc;
