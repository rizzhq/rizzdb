---
id: ADR-0121
title: "Dynamic physical slab MemoryArbitrator and cache hysteresis"
status: accepted
created: 2026-12-28
issues: [IS-k0fa]
---

# ADR-0121 — Dynamic physical slab MemoryArbitrator and cache hysteresis

## Context

Under static `MemoryShares` (`ADR-0088`), evictable read caches (`BlockCache + RowCache`) were
capped at `6/16` (37.5%) of `memory_budget` even when write buffers, query pools, and maintenance
buffers were completely idle — leaving up to 62.5% of configured RAM unused on warm read workloads.
At the same time, per-entry heap allocations across caches and batch I/O buffers caused high
allocator churn and could not hand physical backing buffers seamlessly across `Cache`, `WriteBuffer`,
and `Query` consumers under tight hard caps.

## Decision

1. **Unified 128 KiB physical slab `MemoryArbitrator` (`crates/rizzdb-core/src/memory/arbitrator.rs`):**
   - `MemoryManager` embeds an `Arc<MemoryArbitrator>` managing fixed-size `128 KiB` physical
     `Slab`s (`Box<[u8]>`, never resized), RAII `WorkSlab`s (for `QueryWork` and `WriteBuffer`),
     and refcounted zero-copy `SlabSlice` views (`Arc<Slab>` + offset/len).
   - Every accounting transition executes directly on the `no_std` `ArbitratorAccounting` kernel
     under an O(1) leaf mutex (zero TOCTOU overshoot, zero ABA, zero divergence between production
     and Kani verification).
   - Free slabs are recycled through an iterative singly-linked `FreeSlabPool` under a separate
     O(1) leaf mutex bounded at `max(total_budget / slab_bytes, 4)`. Excess slabs and
     `trim_free_list()` drops always run iteratively outside the mutex (unlock-before-free;
     `RetryAfterReclaiming` under pressure).
   - Gap-free RAII ownership transfers (`WorkSlab::transfer_to`, `into_cache_slab`,
     `claim_from_cache_slab`) move slab accounting between classes atomically without transiently
     releasing bytes back to contending consumers at 100% budget.
2. **Dynamic cache expansion & immediate shrink with `3/4` hysteresis + monotonic release delay:**
   - Default working reserve is `total_budget / 10` (10%), allowing idle evictable caches to expand
     up to `90%` (`total_budget - work_reserve`) while non-cache `MemoryClass` shares remain
     enforced as per-class backpressure caps.
   - `MemoryManager` tracks its own `HysteresisState` over `non_cache_used()` separately from
     `MemoryArbitrator`'s physical slab accounting domain, driven by the same injected
     `MonotonicNanosHook` (`Clock` / `SimClock`). Transient reclaim pressure lowers immediate
     `cache_target` additively across concurrent bursts without latching `high_water`; concurrent
     reclaim callers serialize via an owner-tracked `Condvar` while preserving same-thread
     non-reentrancy, and over-share requests fail cleanly without evicting warm caches.
   - When non-cache usage rises (or a bounded non-cache reservation within its class share hits
     `total_budget`), `MemoryManager::try_reclaim_for_class` triggers cache reclamation, yielding
     cache memory in `< 5 ms`.
   - When non-cache usage falls, the high-water mark releases downward only once both `3/4`
     hysteresis (`actual == 0` or `actual < (high_water / 4) * 3` and
     `actual + slab_bytes <= high_water`) and the monotonic release delay (`50 ms` default) have
     elapsed, preventing cache-size thrashing under bursty workloads.
3. **Single-source-of-truth Kani induction proof:**
   - The pure `no_std` accounting kernel (`ArbitratorAccounting`) encodes exact byte-conservation,
     gap-free transfer, and hysteresis transition rules shared directly between production
     `MemoryArbitrator` and an unbounded `cargo kani` induction harness in
     `crates/rizzdb-core/src/verify_kani.rs`.

## Alternatives considered

- **Keep static 37.5% `MemoryShares::cache`:** leaves >60% of engine memory idle on read-heavy
  workloads and prevents dynamic cache-to-query handover.
- **Instantaneous cache target drop & grow with no hysteresis:** causes rapid cache eviction and
  refill oscillation between short queries; RocksDB's `3/4` threshold + monotonic release delay
  eliminates thrashing while keeping shrink latency at zero.
- **Verify a shadow `BudgetModel` copy in Kani:** risks silent drift from production accounting;
  verifying the production `ArbitratorAccounting` kernel directly keeps proofs authoritative.

## Consequences

- Idle warm-read workloads use up to 90% of `memory_budget` (`LsmConfig::cache_bytes()`); burst
  writes and spilling queries reclaim cache capacity cleanly on demand without OOM.
- `MemoryArbitrator`, `WorkSlab`, and `SlabSlice` provide the shared physical slab foundation for
  `SizeClassSlabCache` (`IS-86fr`) and `io_uring` `IoBatch` (`IS-vg2m`).

## References

- `refs/rocksdb/cache/cache_reservation_manager.cc` (`3/4` hysteresis, monotonic release delay)
- `refs/datafusion/datafusion/execution/src/memory_pool/{mod.rs,merge_memory_pool.rs}` (gap-free `transfer_to`)
- `refs/duckdb/src/storage/block_allocator/block_allocator.cpp` (`RetryAfterReclaiming` free-list trim)
