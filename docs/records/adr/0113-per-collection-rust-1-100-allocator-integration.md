---
id: ADR-0113
title: "Per-collection Rust 1.100 Allocator integration, bounded brakes, and drift verification"
status: proposed
created: 2026-12-24
issues: [IS-eq89, IS-xmnm, IS-s8mr, IS-cprc, IS-qzbw, IS-p090, IS-dncb, IS-knzh]
---

# ADR-0113 — Per-collection Rust 1.100 Allocator integration, bounded brakes, and drift verification

## Context

`MemoryManager` (`ADR-0088`) provides drift-free signed `AtomicI64` accounting across seven fixed
shares, and `QueryMemoryPool` (`ADR-0080`) drives operator spilling on `MemoryClass::Query`.
However, four structural gaps remain: (1) no production caller invokes
`MemoryManager::reserve_hard` or `try_reserve` directly — `TxnSpill`, `MaintenanceRecovery`, and
`read_blob_metered` call unconditional `reserve_tracked`; (2) `Database::with_engine` leaves
`query_pool = None` by default and `with_query(limit)` can push share sums above `total_budget`;
(3) voluntary byte estimators silently miss new types (`ColumnVec::Array` hits `_ => 0` in
`columns_bytes`) and undercount `Vec` over-capacity / post-`clear()` retention; and (4) `ADR-0085`
needs a `6x` heap margin because untracked allocations are invisible until a hard cap aborts.
Rust 1.100 stabilized the core `std::alloc::Allocator` trait for `Vec<T, A>` and `Box<T, A>`,
enabling per-engine, per-class allocator accounting on stable Rust.

## Decision

1. **Isolated `Allocator` in `rizzdb-core` (Rust `1.100.x`):** Upgrade workspace MSRV/toolchain
   from `1.99.1` to `1.100.x` and add one audited `unsafe impl Allocator` module delegating to
   `std::alloc::Global` (zero unwind, lock-free `MemoryManager` atomics, `loom`-compatible):
   - `AccountingAlloc`: always delegates and accounts exact `layout.size()` on `allocate`,
     `grow`, `shrink`, and `deallocate` (for eviction/backpressure classes such as `Cache` and
     `WriteBuffer` where infallible `push` must never abort).
   - Private `BoundedAlloc`: enforces `try_claim_bounded` and returns `Err(AllocError)` on cap
     breach; never exposed directly on raw `Vec<T, BoundedAlloc>` so callers cannot accidentally
     abort the process via infallible `Vec::push`.
   - Public safe wrappers `TrackedBuf` and `TrackedVec<T>` over `BoundedAlloc` exposing only
     fallible mutation (`try_reserve`, `try_push`, `try_extend_from_slice` -> `Result`) that
     cleanly trigger spill or `Error::MemoryBudgetExceeded`.
2. **Brakes for every class (zero lock ranks):** `MemoryManager` never performs I/O or acquires
   locks inside `reserve` or `Allocator::allocate`; callers brake based on lock-free signals
   (following `refs/duckdb/src/include/duckdb/storage/buffer/buffer_pool.hpp` and
   `refs/datafusion/datafusion/execution/src/memory_pool/mod.rs`):
   - Add `MemoryGuard::try_grow(&mut self, delta: u64) -> bool` and drive `TxnSpill` from shared
     `TxnSpill` budget pressure rather than a per-transaction constant alone.
   - Add `MemoryManager::register_consumer(class) -> ConsumerGuard` (`AtomicUsize` active count)
     providing `fair_budget() = share(class) / active.max(1)` for concurrent `TxnSpill` and
     `MaintenanceRecovery` buffer sizing.
   - Bound `read_blob_metered` with `reserve_hard`; rename `reserve_tracked` to
     `reserve_mandatory` and reserve it strictly for audited startup/recovery paths.
3. **Mandatory wiring & exhaustive estimators:** Default `Database::with_engine` to
   `QueryMemoryPool::from_manager`, keep `MemoryShares` sums `<= total_budget` when overriding
   shares, remove `Option<MemoryManager>` / `Option<MemorySlot>` from production constructors,
   and make `*_bytes` estimators exhaustive over all variants (fixing `ColumnVec::Array`).
4. **Third-party allocating crates (wrap by default, replace only for architectural wins):**
   - Never fork third-party crates solely for memory accounting. Keep `roaring` and `rustls` as
     upstream dependencies wrapped in `CountingAlloc`-calibrated RAII guards (`serialized_size()`
     + pre-reserve on deserialize for `roaring`; per-connection calibrated constant for `rustls`).
   - Replace `serde_json::Value` DOM parsing in `rizzdb-core` with a pure-Rust zero-copy
     streaming extractor (`O(depth)` heap) and `TrackedVec`-backed flat tape (`~1.5-2x` input
     size), eliminating `10-20x` DOM amplification and per-row `BTreeMap` overhead while proving
     RFC 8259 parity via a differential oracle + fuzzing against `serde_json`.
5. **Four-layer enforcement (pragmatic >= 85% `O(N)` target, zero blind spots):**
   - **Types:** `TrackedBuf` / `TrackedVec` and non-optional `MemoryManager` parameters.
   - **`clippy.toml`:** disallow `MemoryManager::unlimited` and `MemoryManager::reserve_mandatory`
     outside tests and explicit audited `#[allow]` sites.
   - **`cargo xtask check-disallowed`:** default-on crate coverage (with small explicit file
     allowlist) requiring `Tracked*` or `// mem-bounded: <reason>` on data-path struct collection
     fields, forbidding `_ =>` wildcards in `*_bytes` estimators, forbidding `QueryMemoryPool::new`
     outside tests, and restricting `unsafe impl Allocator` to the single `rizzdb-core` module.
   - **Runtime Drift Oracle & server telemetry:** add an exhaustive `DataType` × workload
     `N`-vs-`4N` coverage test (`CountingAlloc` vs. `MemoryManager`, inspired by
     `refs/datafusion/datafusion/execution/src/memory_pool/drift.rs`) asserting
     `delta_tracked >= 0.75 * delta_actual` and zero post-drop leak, plus an optional thin
     `CountingAlloc<A = std::alloc::System>` (generic over `GlobalAlloc` so `MS-0048` can swap
     the backing allocator without touching telemetry) in `rizzdb-server` exposing
     `rizzdb_memory_untracked_bytes` and a soft admission-control ceiling before OS OOM.

## Alternatives considered

- **Enforcing limits via `#[global_allocator]` (like `refs/clickhouse/src/Common/MemoryTracker.h`):**
  Rejected (`ADR-0045`, `ADR-0064`, `ADR-0088`); `GlobalAlloc` failure aborts Rust processes
  instead of returning `Result` or spilling, breaks embeddable library isolation, and suffers
  cross-thread ownership drift without per-allocation headers.
- **Forking `roaring` or `rustls` to inject `Allocator`:** Rejected; maintenance and TLS
  security/CVE burden far outweigh the cost of calibrated wrappers verified by the Drift Oracle.
- **Byte-exact accounting on every small `Vec`/`String` (AST, planner, schema metadata):**
  Rejected; adds heavy churn and atomic contention for `< 10%` of heap while OS/allocator
  fragmentation remains `~15-20%`. Covering all `O(N)` data paths (`>= 85%` of live heap) and
  enforcing bounded drift via the `N`-vs-`4N` oracle achieves production safety cleanly.

## Consequences

- Adds a second tightly audited `unsafe` module in the workspace (amending `ADR-0028` once
  implemented, enforced by `tools/xtask`), while keeping the engine pure Rust (`ADR-0045`).
- `std` `String`, `HashMap`, `BTreeMap`, and `Arc<T, A>` do not yet carry `A: Allocator` in Rust
  1.100 (`allocator_ext`); they remain covered by exhaustive estimators, flat `TrackedVec`-backed
  tables, and the `N`-vs-`4N` Drift Oracle, and can adopt `Allocator` incrementally as `std`
  expands.
