# ADR-0113 — Per-collection Rust 1.100 `Allocator` integration and drift verification

- **Status:** accepted
- **Created:** 2026-12-24
- **Amends:** [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)
- **Amended by:** [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)
- **Related:** [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md), [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md), [ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)

## Context

Voluntary byte estimators over `MemoryManager` ([ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md))
silently drift as new types and buffers are added, undercount `Vec` over-capacity and post-`clear()`
retention, and require wide safety margins (`6×`) in heap-cap oracles. Rust 1.100 stabilized
`std::alloc::Allocator` for `Vec<T, A>` and `Box<T, A>`, enabling per-engine, per-class exact
allocation accounting on stable Rust without a process-aborting global allocator.

## Decision

Route `O(N)` data-path heap allocations through **per-collection `Allocator` wrappers** backed by
`MemoryManager`, verified continuously by static lints and a runtime Drift Oracle:

1. **Audited `Allocator` seam (`crates/rizzdb-core/src/memory/alloc.rs`):** One narrowly audited
   `unsafe` module provides `AccountingAlloc` (always delegates, accounts exact `layout.size()`
   for evictable/backpressure classes) and private `BoundedAlloc` wrapped exclusively in fallible
   types (`TrackedVec<T>`, `TrackedBuf`, returning `Result` to trigger spill or
   `Error::MemoryBudgetExceeded`, never exposing infallible `Vec::push` over `BoundedAlloc`).
2. **Third-party crates & JSON:** Keep `roaring` and `rustls` upstream under
   `CountingAlloc`-calibrated RAII guards rather than forking; replace `serde_json::Value` DOM
   trees with a zero-copy streaming extractor and `TrackedVec`-backed flat `JsonTape`.
3. **Static + runtime verification:** `cargo xtask check-disallowed` enforces tracked collections
   and exhaustive byte estimators across production crates, while `CountingAlloc`,
   `MemoryDriftTracker`, `QueryAllocScope`, and the `N`-vs-`4N` Drift Oracle enforce
   `delta_tracked >= 0.75 * delta_actual` with zero post-drop leaks.

## Alternatives considered

- **Enforcing budgets via `#[global_allocator]`:** Returning null from `GlobalAlloc` aborts Rust
  processes instead of returning `Result` or spilling and breaks embedded multi-engine isolation.
- **Forking third-party crates (`roaring`, `rustls`) to inject `Allocator`:** Maintenance and TLS
  security burden outweigh calibrated wrappers verified by the Drift Oracle.
- **Byte-exact `Allocator` plumbing on every small AST/metadata allocation:** Adds atomic
  contention for `< 10%` of heap while OS fragmentation remains `~15–20%`.

## Consequences

- `O(N)` engine and query buffers account exact heap capacity automatically, preventing silent
  estimator drift across new data types and operators.
- `std` collections lacking `A: Allocator` in Rust 1.100 (`HashMap`, `BTreeMap`, `String`) stay
  covered by exhaustive estimators, flat `TrackedVec`-backed structures, and the Drift Oracle.

*Current specification:* [Memory & I/O](../internals/memory-and-io.md).

## Amendments

### 2026-12-29 — [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)

Adds dynamic 128 KiB physical `WorkSlab` arbitration with cache hysteresis alongside per-collection allocator wrappers.
