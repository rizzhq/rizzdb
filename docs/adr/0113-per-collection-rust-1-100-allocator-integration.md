# ADR-0113 — Per-collection Rust 1.100 Allocator integration, bounded brakes, and drift verification

- **Status:** accepted
- **Created:** 2026-12-24
- **Amends:** [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)
- **Amended by:** [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)
- **Related:** [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md), [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md), [ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)

## Context

`MemoryManager` ([ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)) provides drift-free signed `AtomicI64` accounting across seven fixed
shares, and `QueryMemoryPool` ([ADR-0080](0080-explicit-query-context-one-memory-reservation.md)) drives operator spilling on `MemoryClass::Query`.
However, four structural gaps remain: (1) no production caller invokes
`MemoryManager::reserve_hard` or `try_reserve` directly — `TxnSpill`, `MaintenanceRecovery`, and
`read_blob_metered` call unconditional `reserve_tracked`; (2) `Database::with_engine` leaves
`query_pool = None` by default and `with_query(limit)` can push share sums above `total_budget`;
(3) voluntary byte estimators silently miss new types (`ColumnVec::Array` hits `_ => 0` in
`columns_bytes`) and undercount `Vec` over-capacity / post-`clear()` retention; and (4) [Testing & Verification](../internals/testing.md)
needs a `6x` heap margin because untracked allocations are invisible until a hard cap aborts.
Rust 1.100 stabilized the core `std::alloc::Allocator` trait for `Vec<T, A>` and `Box<T, A>`,
enabling per-engine, per-class allocator accounting on stable Rust.

## Decision

1. **Isolated `Allocator` in `rizzdb-core` (Rust `1.100.1`):** Upgrade workspace MSRV/toolchain
   (`rust-toolchain.toml` to `1.100.1`, `rust-version = "1.100"` in `Cargo.toml`) and add one
   audited `unsafe impl Allocator` / `GlobalAlloc` module
   (`crates/rizzdb-core/src/memory/alloc.rs`) delegating to `std::alloc::Global` / `System` (zero
   unwind, lock-free `MemoryManager` atomics, `loom`-compatible):
   - `AccountingAlloc`: always delegates and accounts exact `layout.size()` on `allocate`,
     `grow`, `shrink`, and `deallocate` (for eviction/backpressure classes such as `Cache` and
     `WriteBuffer` where infallible `push` must never abort).
   - Private `BoundedAlloc`: enforces `try_claim_bounded` and returns `Err(AllocError)` on cap
     breach; never exposed directly on raw `Vec<T, BoundedAlloc>` so callers cannot accidentally
     abort the process via infallible `Vec::push`.
   - Public safe wrappers `TrackedBuf` and `TrackedVec<T>` over `BoundedAlloc` exposing only
     fallible mutation (`try_reserve`, `try_push`, `try_extend_from_slice` -> `Result`) that
     cleanly trigger spill or `Error::MemoryBudgetExceeded`.
   - Generic `CountingAlloc<A = std::alloc::System>` + thread-local `QueryAllocScope` (and
     `PauseScope` for shared cache paths) for abort-free process-wide and per-query allocation
     observability in binaries (`rizzdb-server`, `rizzdb-bench`).
2. **Brakes for every class (zero lock ranks):** `MemoryManager` never performs I/O or acquires
   locks inside `reserve` or `Allocator::allocate`; callers brake based on lock-free signals:
   - Add `MemoryGuard::try_grow(&mut self, delta: u64) -> bool` and drive `TxnSpill` from shared
     `TxnSpill` budget pressure rather than a per-transaction constant alone.
   - Add `MemoryManager::register_consumer(class) -> ConsumerGuard` (`AtomicUsize` active count)
     providing `fair_budget() = share(class) / active.max(1)` for concurrent `TxnSpill` and
     `MaintenanceRecovery` buffer sizing (always checking both per-consumer and global/share
     limits, and unregistering quiescent consumers).
   - Bound `read_blob_metered` with `reserve_hard`; rename `reserve_tracked` to
     `reserve_mandatory` and reserve it strictly for audited startup/recovery paths.
3. **Mandatory wiring & exhaustive estimators:** Default `Database::with_engine` to
   `QueryMemoryPool::from_manager`, keep `MemoryShares` sums `<= total_budget` when overriding
   shares, remove `Option<MemoryManager>` / `Option<MemorySlot>` from production constructors,
   and make `*_bytes` estimators exhaustive over all variants (fixing `ColumnVec::Array` and
   `Int128`, keeping `Value` dispatch inside `value.rs` per [SQL & Type System](../internals/sql-and-types.md)).
4. **Third-party allocating crates (wrap by default, replace only for architectural wins):**
   - Never fork third-party crates solely for memory accounting. Keep `roaring` and `rustls` as
     upstream dependencies wrapped in `CountingAlloc`-calibrated RAII guards: container-aware
     heap model (`statistics()` + calibrated per-container `Container`/slack overhead, plus
     header-validated pre-deserialization reservation) for `roaring` (avoiding the 5–10x
     `serialized_size()` undercount on sparse containers), and per-connection calibrated constant
     for `rustls`.
   - Replace `serde_json::Value` DOM parsing in `rizzdb-core` (`json.rs` and `value.rs`) with a
     pure-Rust zero-copy streaming extractor (`O(depth)` heap) and `TrackedVec`-backed flat tape
     (`~1.5-2x` input size), eliminating `10-20x` DOM amplification and per-row `BTreeMap`
     overhead while proving RFC 8259 parity via a differential oracle + fuzzing against
     `serde_json`.
5. **Four-layer enforcement (pragmatic >= 75% `N`-vs-`4N` `O(N)` coverage, zero blind spots):**
   - **Types:** `TrackedBuf` / `TrackedVec` and non-optional `MemoryManager` parameters.
   - **`cargo xtask check-disallowed`:** AST-aware production-only bans on
     `MemoryManager::unlimited`, `QueryMemoryPool::new`, and unaudited `reserve_mandatory` /
     `grow_mandatory` / `resize_mandatory`; default-on crate coverage (with small explicit file
     allowlist) requiring `Tracked*` / `Accounting*` or `// mem-bounded: <reason>` on data-path
     struct collection fields; forbidding `_ =>` wildcards in `*_bytes` / `approx_bytes`
     estimators; and restricting `unsafe` to the audited allocator module(s).
   - **Runtime Drift Oracle, server telemetry, & per-query `QueryAllocScope`:** add an exhaustive
     `DataType` × workload `N`-vs-`4N` coverage test (`CountingAlloc` vs. `MemoryManager`) asserting
     `delta_tracked >= 0.75 * delta_actual` and zero post-drop leak; install abort-free
     `CountingAlloc<A = std::alloc::System>` in `rizzdb-server` exposing
     `rizzdb_memory_untracked_bytes` (on `/metrics` and `/metrics.json`) and a soft admission
     ceiling before OS OOM (comparing against live allocated bytes, never raw OS RSS); and wire
     thread-local `QueryAllocScope`
     (with `PauseScope` around shared cache paths) to report real per-query allocation stats
     (`alloc_bytes`, `alloc_count`, `peak_live_bytes`) in `EXPLAIN ANALYZE` and server
     diagnostics.

## Alternatives considered

- **Enforcing limits via `#[global_allocator]`:**
  Rejected ([Query Execution](../internals/query-execution.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)); `GlobalAlloc` failure aborts Rust processes
  instead of returning `Result` or spilling, breaks embeddable library isolation, and suffers
  cross-thread ownership drift without per-allocation headers.
- **Forking `roaring` or `rustls` to inject `Allocator`:** Rejected; maintenance and TLS
  security/CVE burden far outweigh the cost of calibrated wrappers verified by the Drift Oracle.
- **Byte-exact accounting on every small `Vec`/`String` (AST, planner, schema metadata):**
  Rejected; adds heavy churn and atomic contention for `< 10%` of heap while OS/allocator
  fragmentation remains `~15-20%`. Covering all `O(N)` data paths (`>= 85%` of live heap) and
  enforcing bounded drift via the `N`-vs-`4N` oracle achieves production safety cleanly.

## Consequences

- Adds a second tightly audited `unsafe` module in the workspace (amending [Memory & I/O](../internals/memory-and-io.md) once
  implemented, enforced by `tools/xtask`), while keeping the engine pure Rust on the system allocator.
- `std` `String`, `HashMap`, `BTreeMap`, and `Arc<T, A>` do not yet carry `A: Allocator` in Rust
  1.100 (`allocator_ext`); they remain covered by exhaustive estimators, flat `TrackedVec`-backed
  tables, and the `N`-vs-`4N` Drift Oracle, and can adopt `Allocator` incrementally as `std`
  expands.

## Amendments

### 2026-12-29 — [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)

Adds dynamic 128 KiB physical `WorkSlab` arbitration with cache hysteresis alongside per-collection allocator wrappers.
