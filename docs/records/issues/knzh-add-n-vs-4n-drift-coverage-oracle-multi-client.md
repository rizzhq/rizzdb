---
id: IS-knzh
title: "Add N-vs-4N Drift Coverage Oracle, multi-client pressure tests, and server untracked-memory metric"
status: planned
priority: P1
milestone: MS-0047
depends: [IS-eq89, IS-s8mr, IS-cprc, IS-qzbw, IS-p090]
created: 2026-12-24
adrs: [ADR-0113]
---

# IS-knzh — Add N-vs-4N Drift Coverage Oracle, multi-client pressure tests, and server untracked-memory metric

## Goal

Close the blind spots that static linting cannot see (calibrated third-party crate regressions in
`roaring` and `rustls`; indirect `String`/`Arc` allocations; `std` `HashMap`/`BTreeMap`; and
logical retention leaks) with runtime drift verification and server telemetry (`ADR-0113`,
inspired by `refs/datafusion/datafusion/execution/src/memory_pool/drift.rs`):

1. **Exhaustive `N`-vs-`4N` Drift Coverage Oracle (`rizzdb-bench` under `CountingAlloc`):**
   - Cover an exhaustive matrix of every `DataType` (compile-time exhaustive match so new types
     cannot skip the oracle, explicitly including `Text`, `Json`, `Bytes`, `Array`, `Int128`,
     `Decimal`) × core `O(N)` paths (full scan + `ResultSet`, `ORDER BY` / `GROUP BY` / hash
     join, `BlockCache` warmup, large `Txn` write-set, `COPY`, `read_blob`, `pgwire` portal)
     plus default `Database::create()` (no manual `query_memory_limit`).
   - Run each workload at scale `N` and `4N` and compare
     `delta_actual = CountingAlloc(4N) - CountingAlloc(N)` against
     `delta_tracked = MemoryManager(4N) - MemoryManager(N)`.
   - Assert `delta_tracked >= 0.75 * delta_actual` (eliminating fixed `O(1)` noise while catching
     any linear `O(N)` blind spot immediately) and verify both `MemoryManager` and
     `CountingAlloc` return to baseline after drop.
2. **Multi-client / multi-txn concurrency pressure tests:**
   - Extend the `ADR-0085` resource oracle (`crates/rizzdb-bench/tests/resource/`) with `ARRAY` /
     `JSON` / `BYTES` fixtures and a concurrent `K`-client / `K`-transaction suite (`K = 16`)
     under a tight shared `memory_budget` and `CountingAlloc` cap, tightening the resource
     oracle's cap multiple as coverage improves.
3. **`rizzdb-server` drift telemetry and soft OOM guard:**
   - Add an optional `process_allocated_bytes: Option<Arc<dyn Fn() -> u64 + Send + Sync>>` hook
     to `MemoryManager` (default `None` in the embedded library so `loom` and embedders remain
     unaffected).
   - Install a thin, abort-free `CountingAlloc<A = std::alloc::System>` generic over any
     `GlobalAlloc` (hosted in `rizzdb-core::memory::alloc`) in the `rizzdb-server` binary (no hard
     abort cap) wired to `MemoryManager`, exposing `rizzdb_memory_untracked_bytes` (and unified
     `MemoryManager` fields) in both Prometheus (`/metrics`) and JSON (`/metrics.json`) metrics,
     plus an optional soft admission-control ceiling that triggers `reclaim()` or rejects new
     allocations with `MemoryBudgetExceeded` before the Linux OOM killer fires (comparing against
     live allocated bytes, never raw OS RSS, and keeping the backing allocator trivially swappable
     for `MS-0048`).
4. **Per-query real allocation telemetry (`QueryAllocScope` + `EXPLAIN ANALYZE`):**
   - Add a lightweight thread-local `QueryAllocScope` (and `PauseScope` around shared
     `BlockCache`/`RowCache` allocations/evictions, with thread-local batching to avoid atomic RMW
     overhead on every small allocation) observed by `CountingAlloc<A>` so every query running on
     a thread (including `rizzdb-server` thread-per-connection and `portal_stream` worker threads)
     records real `alloc_bytes`, `alloc_count`, and `peak_live_bytes` alongside `QueryMemoryPool`
     tracked peak.
   - Surface these real per-query allocation stats in `EXPLAIN ANALYZE` output (verified over
     `pgwire` against `rizzdb-server`) and per-query drift diagnostics, with zero overhead when no
     `CountingAlloc` is installed in embedded usage.
