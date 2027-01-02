# ADR-0139 — Unified SharedMemoryLedger coupling MemoryManager and MemoryArbitrator

- **Status:** accepted
- **Created:** 2027-01-02
- **Amends:** [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)
- **Related:** [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)

## Context

[ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md) kept `MemoryManager`'s non-cache `TrackedBuf` accounting separate from `MemoryArbitrator`'s physical `WorkSlab` accounting domain. Under concurrent query and write-buffer load, each domain could independently reserve up to `total_budget`, allowing combined physical RAM usage to reach `2x memory_budget`. In addition, when `soft_process_limit` triggered `reclaim_hook()`, evicted slabs returned to `MemoryArbitrator`'s `FreeSlabPool` instead of being released to the OS allocator, leaving process RSS elevated.

## Decision

1. **Single additive `SharedMemoryLedger`:** Couple `MemoryManager` (`TrackedBuf` / `MemoryGuard`) and `MemoryArbitrator` (`WorkSlab` / cache slabs) through one shared atomic `SharedMemoryLedger` enforcing the single invariant:
   `non_cache_tracked_bytes + slab_bytes <= total_budget`.
2. **Coordinated reclamation across both domains:** When either a `MemoryManager` class reservation or a `MemoryArbitrator` work-slab claim would exceed `total_budget`, it triggers cache eviction through the shared reclaim path (`reclaim_hook`) and retries against the unified ledger before returning `MemoryLimitExceeded`.
3. **Free-pool trimming on reclaim:** After invoking `reclaim_hook()` in `soft_process_limit`, cache reclaim, and non-cache retry paths, trim `MemoryArbitrator`'s recycled `FreeSlabPool` (`trim_free_list()`) outside locks so freed backing slabs immediately return to the OS allocator and reduce process RSS.

## Alternatives considered

- **Split `memory_budget` 50/50 between `MemoryManager` and `MemoryArbitrator`:** Prevents `2x` overshoot, but halves usable memory for workloads dominated by either query operators or slab buffers.
- **Rely solely on `soft_process_limit` without coupling ledgers:** Still permits transient `2x` overshoot before process-wide allocator metrics trigger backpressure.

## Consequences

- `TrackedBuf` reservations and physical `WorkSlab` allocations share one hard ceiling (`total_budget`) with zero `2x` additive overshoot.
- Evictions triggered by `soft_process_limit` release physical slab backing memory promptly rather than retaining idle slabs in `FreeSlabPool`.

*Current specification:* [Memory & I/O](../internals/memory-and-io.md).
