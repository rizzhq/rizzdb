---
id: IS-knzh
title: "Add N-vs-4N Drift Coverage Oracle, multi-client pressure tests, and server untracked-memory metric"
status: done
priority: P1
milestone: MS-0047
depends: [IS-eq89, IS-s8mr, IS-cprc, IS-qzbw, IS-p090]
created: 2026-12-24
adrs: [ADR-0113]
closed: 2026-12-25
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

## Behavior

- **Per-query real allocation telemetry (`QueryAllocScope` + `QueryAllocPauseGuard`):**
  - Added thread-local [`QueryAllocScope`](../../../crates/rizzdb-core/src/memory/alloc.rs) (`!Send + !Sync`)
    and [`QueryAllocPauseGuard`](../../../crates/rizzdb-core/src/memory/alloc.rs) (`!Send + !Sync`) with
    a separate `Cell<bool>` re-entrancy guard + RAII reset ahead of `UnsafeCell` access (zero aliasing
    UB), observed by generic `CountingAlloc<A>` with zero overhead when no `CountingAlloc` is
    installed.
  - Shared cache allocations and evictions (`BlockCache` in `crates/rizzdb-lsm/src/cache.rs`,
    `RowCache` in `crates/rizzdb-store/src/lsm/row_cache.rs` and `read.rs`) run inside
    `QueryAllocScope::pause()`.
  - `EXPLAIN ANALYZE` (`crates/rizzdb-query/src/sql/mod.rs`) runs inside a `QueryAllocScope` (and
    propagates `QueryAllocScope::current()` into `rizzdb-portal` worker threads in
    `crates/rizzdb-server/src/protocol/portal_stream.rs`) and appends
    `Allocator: alloc_bytes=... alloc_count=... peak_live_bytes=... tracked_peak_bytes=...`.
- **Server drift telemetry & soft admission ceiling (`MemoryManager` + `rizzdb-server`):**
  - Added `ProcessAllocatedHook`, `MemoryManager::{set_process_allocated_hook, set_soft_process_limit, soft_process_limit, process_allocated_bytes, untracked_bytes, reclaim_for_soft_limit}`, and
    `soft_reclaim_pressure` wired into `cache_target()` so soft-limit reclaim genuinely shrinks and
    evicts `BlockCache`/`RowCache` before rejecting with `MemoryBudgetExceeded` (keeping
    `try_claim_bounded` lock-free and panic-safe inside `BoundedAlloc`).
  - Installed abort-free `#[global_allocator] static SERVER_ALLOC: CountingAlloc<System>` in
    `crates/rizzdb-server/src/bin/rizzdb-server.rs`, added `--soft-memory-limit-mb` /
    `--soft-memory-limit-bytes` CLI flags and `ServerConfig::{process_allocated_bytes, soft_memory_limit_bytes}`,
    and exposed `rizzdb_memory_untracked_bytes`, `rizzdb_memory_process_allocated_bytes`, and
    `rizzdb_memory_soft_limit_bytes` on `GET /metrics` and `GET /metrics.json` (`crates/rizzdb/src/metrics.rs`).
- **Real production blind spots caught and fixed by the new oracles:**
  - `QueryRows::try_from_result_set_metered` (`crates/rizzdb/src/lib.rs`): fixed unmetered
    `Vec<Vec<Value>>` materialization across all 12 `Database`/`PreparedStatement`/`Connection`
    query sites (narrow scalar drift improved from `0.074x–0.384x` to `0.994x–0.996x`).
  - `read_blob_metered` (`crates/rizzdb-log/src/blob.rs`) & `Json::parse` (`crates/rizzdb-core/src/value.rs`):
    eliminated the `2x` copy on `BlobKind::Bytes` and `BlobKind::Array` by reading directly into a
    single pre-reserved `Arc<[u8]>` (`1.000x`, halving peak heap), added a canonical fast path in
    `Json::parse` eliminating an extra `N`-byte `String` copy (`3N -> 2N`), and metered the
    `Arc<str>` overlap on `Text`/`Json` (`0.500x / 0.667x -> 1.000x`).
  - `execute_sql_with` (`crates/rizzdb-query/src/sql/mod.rs`): routed ad-hoc SQL execution through
    `prepare_sql_with` and reserved `2 * estimated_ast_bytes()`, closing an unmetered `parse(sql)`
    bypass caught when tightening `ADR-0085` `CAP_MULTIPLE` from `6x` to `4x` (`DeepExpressions`
    case 208 peak dropped from `42.55 MiB` to `9.26 MiB`).
- **Finalized `ADR-0113`:** moved [`ADR-0113`](../adr/0113-per-collection-rust-1-100-allocator-integration.md)
  to `status: accepted`.

## Tests

- `crates/rizzdb-core/src/memory/alloc.rs` & `mod.rs`: unit tests for `QueryAllocScope` (nesting,
  pause, cross-thread worker attachment), `ProcessAllocatedHook` + `untracked_bytes` +
  `cache_target` shrink during `reclaim_for_soft_limit`, and 7/7 Loom schedules including
  `loom_concurrent_classes_global_budget_and_slot_zero_drift`.
- `crates/rizzdb-bench/tests/drift_oracle.rs`: compile-time exhaustive 17-entry `DataType` ×
  Row/Column scan (`default_config_*`: `1.005x` / `0.878x`), isolated `O(1)`-output `ORDER BY`
  (`1.022x`), `GROUP BY` (`1.733x`), `Hash Join` (`0.938x`), all 17 individual `DataType`s
  (`0.994x–2.195x`), `BlockCache` warmup (`0.975x`), `Txn` write-set (`0.826x`), bulk insert
  `WriteBuffer` (`0.888x`), all 4 `BlobKind`s (`1.000x` each), and `K = 16` concurrent txns under
  a tight `1 MiB` budget with real `MemoryBudgetExceeded` rejections and `0 B` drift.
- `crates/rizzdb-server/tests/alloc_telemetry.rs` (wired into push CI & `check-closeout.py`):
  `EXPLAIN ANALYZE` (`alloc_bytes`, `alloc_count`, `peak_live_bytes`, `tracked_peak_bytes > 0`)
  over `pgwire`, `/metrics` & `/metrics.json` drift gauges, live `BlockCache` eviction + SQLSTATE
  `53200` rejection under `soft_memory_limit_bytes`, `K = 16` concurrent `pgwire` clients under a
  tight `1 MiB` budget with `0 B` drift, plus `N`-vs-`4N` drift checks for `COPY FROM STDIN` and
  suspended `pgwire` extended-query portals (`0.971x`, `0 B` leaked after disconnect).
- `crates/rizzdb-bench/tests/resource/main.rs`: tightened `CAP_MULTIPLE` from `6` to `4`, added
  `fat_rich` (`BYTEA`, `JSON`, `TEXT[]` > `4x` cap per column) + `array_agg` large-input case;
  all 400 `release-checked` cases (`seed=1`) passed with max peak `14,349 KiB` (`< 1.8x` of `8 MiB`
  pool), and `pinned_wide_rows_smoke` passes under `--profile ci` (`5.62 s`).

## Outcome

- All `IS-knzh` deliverables implemented, reviewed by a fresh concurrency/safety agent (8/8 review
  findings resolved), and verified via unit tests, 7/7 Loom schedules, 31-workload `N`-vs-`4N`
  Drift Coverage Oracle, 4× `ADR-0085` resource oracle (400 cases + smoke), and `pgwire`/HTTP
  server telemetry tests (`rizzdb-server::alloc_telemetry`).

