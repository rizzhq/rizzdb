# ADR-0121 — Dynamic physical slab MemoryArbitrator and cache hysteresis

- **Status:** accepted
- **Created:** 2026-12-28
- **Amends:** [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md)
- **Related:** [ADR-0014](0014-lsm-row-store.md), [ADR-0120](0120-server-cgroup-aware-resource-auto-sizing-and.md), [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md), [ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)

## Context

Under static `MemoryShares` ([ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)), evictable read caches (`BlockCache + RowCache`) were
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
  refill oscillation between short queries; a `3/4` threshold + monotonic release delay
  eliminates thrashing while keeping shrink latency at zero.
- **Verify a shadow `BudgetModel` copy in Kani:** risks silent drift from production accounting;
  verifying the production `ArbitratorAccounting` kernel directly keeps proofs authoritative.

## Consequences

- Idle warm-read workloads use up to 90% of `memory_budget` (`LsmConfig::cache_bytes()`); burst
  writes and spilling queries reclaim cache capacity cleanly on demand without OOM.
- `MemoryArbitrator`, `WorkSlab`, and `SlabSlice` provide the shared physical slab foundation for
  `SizeClassSlabCache` ([ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md)) and `io_uring` `IoBatch` ([ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)).

## Amendments

### 2026-12-31

Eliminated the separate arbitrator budget ceiling and `.max(...)` external non-cache floor
reconciliation in favor of exact disjoint accounting over `SharedMemoryLedger`
([ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)):

- Replaced `external_non_cache_hook` and all `.max(...)` non-cache approximations in
  `ArbitratorAccounting` and `MemoryArbitrator` with exact disjoint `ExternalUsage { non_cache_bytes,
  cache_bytes }` addition (`combined_non_cache_bytes`, `combined_cache_bytes`,
  `combined_total_used_bytes`), verified by unbounded Kani induction in
  `crates/rizzdb-core/src/verify_kani.rs`.
- `try_charge_cache_meta_with_ext` enforces `cache_target_with_ext` in addition to
  `total_budget_bytes` so shard metadata growth cannot encroach on `work_reserve_bytes`, and
  `MemoryArbitrator::available_cache_target_bytes` subtracts disjoint non-arbitrator cache usage
  (`BlockCache` `LruIndex` + `RowCache`) when sizing slab-cache shards.
