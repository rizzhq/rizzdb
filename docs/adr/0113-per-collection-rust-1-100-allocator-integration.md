# ADR-0113 — Per-collection Rust 1.100 Allocator integration, bounded brakes, and drift verification

- **Status:** accepted
- **Created:** 2026-12-24
- **Amends:** [ADR-0010](0010-scalar-data-types.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0028](0028-counting-allocator-for-rizzdb-memory.md), [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0085](0085-resource-oracle-generated-statements-under-a.md), [ADR-0086](0086-explain-text-of-the-new-engine-s-plans.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0101](0101-read-only-offline-verify-via-copy-on-write-vfs.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md), [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md)
- **Amended by:** [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md), [ADR-0120](0120-server-cgroup-aware-resource-auto-sizing-and.md), [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md), [ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)
- **Related:** [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md), [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md)

## Context

`MemoryManager` ([ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)) provides drift-free signed `AtomicI64` accounting across seven fixed
shares, and `QueryMemoryPool` ([ADR-0080](0080-explicit-query-context-one-memory-reservation.md)) drives operator spilling on `MemoryClass::Query`.
However, four structural gaps remain: (1) no production caller invokes
`MemoryManager::reserve_hard` or `try_reserve` directly — `TxnSpill`, `MaintenanceRecovery`, and
`read_blob_metered` call unconditional `reserve_tracked`; (2) `Database::with_engine` leaves
`query_pool = None` by default and `with_query(limit)` can push share sums above `total_budget`;
(3) voluntary byte estimators silently miss new types (`ColumnVec::Array` hits `_ => 0` in
`columns_bytes`) and undercount `Vec` over-capacity / post-`clear()` retention; and (4) [ADR-0085](0085-resource-oracle-generated-statements-under-a.md)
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
   `Int128`, keeping `Value` dispatch inside `value.rs` per [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)).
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
  Rejected ([ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)); `GlobalAlloc` failure aborts Rust processes
  instead of returning `Result` or spilling, breaks embeddable library isolation, and suffers
  cross-thread ownership drift without per-allocation headers.
- **Forking `roaring` or `rustls` to inject `Allocator`:** Rejected; maintenance and TLS
  security/CVE burden far outweigh the cost of calibrated wrappers verified by the Drift Oracle.
- **Byte-exact accounting on every small `Vec`/`String` (AST, planner, schema metadata):**
  Rejected; adds heavy churn and atomic contention for `< 10%` of heap while OS/allocator
  fragmentation remains `~15-20%`. Covering all `O(N)` data paths (`>= 85%` of live heap) and
  enforcing bounded drift via the `N`-vs-`4N` oracle achieves production safety cleanly.

## Consequences

- Adds a second tightly audited `unsafe` module in the workspace (amending [ADR-0028](0028-counting-allocator-for-rizzdb-memory.md) once
  implemented, enforced by `tools/xtask`), while keeping the engine pure Rust on the system allocator.
- `std` `String`, `HashMap`, `BTreeMap`, and `Arc<T, A>` do not yet carry `A: Allocator` in Rust
  1.100 (`allocator_ext`); they remain covered by exhaustive estimators, flat `TrackedVec`-backed
  tables, and the `N`-vs-`4N` Drift Oracle, and can adopt `Allocator` incrementally as `std`
  expands.

## Amendments

### 2026-12-25

Tightened static enforcement across `cargo xtask check-disallowed` and `cargo xtask health` to
eliminate the lint blind spots that allowed memory-accounting and FD-pooling bypasses to pass CI:

1. **Ban `MemoryManager::new(...)` in production** (matching `QueryMemoryPool::new`, allowlisted
   only for the standalone offline verifier `crates/rizzdb-txn/src/verify/offline.rs`); production
   engine/server initialization uses `MemoryManager::with_shares`, preventing throwaway local
   managers inside live engine subsystems.
2. **Flag unbounded non-constant `Vec`/`VecDeque`/`HashMap::with_capacity(...)`** in data-path
   crates (`rizzdb-{exec,lsm,txn,store,index,server}`) unless bounded by a compile-time constant,
   an explicit `.min(...)`/`.clamp(...)`, an immutable linear `.len()` expression of an
   already-resident collection, a `Tracked*`/`Accounting*` container, or an audited
   `// mem-bounded: <reason>` marker.
3. **Ratchet `direct_vfs_handles` and `mem_bounded` (`// mem-bounded:` count in production lines)**
   per subsystem in `tools/xtask/health-ratchet.json` via `cargo xtask health --check` so raw
   `vfs.open_read()` leaks outside `FilePool` and escape-hatch comment counts cannot grow silently.

### 2026-12-27

Closed the remaining collection-accounting and hash-determinism gaps without waiting for unstable
`allocator_ext` or adding external hash-table dependencies:

1. **Fallible tracked collections (`crates/rizzdb-core/src/memory/collections.rs`):** Added
   `TrackedString` (UTF-8 wrapper over `TrackedVec<u8>`, confining the single
   `str::from_utf8_unchecked` to `TrackedUtf8::as_str` in `memory/alloc.rs`), deterministic
   open-addressing `TrackedHashMap<K, V>` and `TrackedHashSet<K>` (fixed-seed `FxHasher::folded()`,
   1-byte H2 control tags, `TrackedVec`-backed `ctrl`/`slots` with exact byte accounting, OOM-safe
   growth rollback, and drop-safe `TrackedHashMapDrain`), and `TrackedArc<T>` (pre-reserving exact
   `ArcInner` layout plus optional extra bytes via `MemoryGuard` or `SharedResources`).
2. **Deterministic `FxMap`/`FxSet` & `clippy.toml` ban:** Replaced `FxMap`'s `std::collections::HashMap`
   alias in `crates/rizzdb-core/src/hash.rs` with zero-`unsafe`, `no_std`/`alloc`-ready
   `FxMap`/`FxSet`, banned `std::collections::hash_map::RandomState`, `std::collections::HashMap`,
   and `std::collections::HashSet` in `clippy.toml` (allowing `RandomState` solely in
   `StdVfs::random_u64`), wired `Statement::random_u64` to `Vfs::random_u64` (with SplitMix64
   fallback for standalone `Resources`), and included `FxMap`/`FxSet` in `xtask`
   `RAW_COLLECTION_TYPES` / `WITH_CAPACITY_TYPES` so deterministic maps remain subject to
   `ADR-0113` memory-accounting enforcement.

### 2026-12-28

Enforced a strictly lock-free, non-reentrant `std::alloc::Allocator` boundary on `BoundedAlloc`
and moved soft-limit reclamation cleanly outside allocator calls:

1. **Lock-free `Resources` allocator boundary (`crates/rizzdb-core/src/ctx.rs`, `memory/alloc.rs`):**
   Added `Resources::try_claim_lock_free`, `Resources::release_lock_free`, and
   `Resources::try_reclaim_for`. `BoundedAlloc::{try_claim, release}` invoke only the lock-free
   atomic methods inside `std::alloc::Allocator`, never acquiring a mutex or triggering cache
   eviction; `BoundedAlloc::try_reclaim_for` delegates to `Resources::try_reclaim_for` outside the
   allocator retry boundary for both `BoundedBacking::Manager` and `BoundedBacking::Query`.
2. **Lock-free `Statement::Account` & `VerifyResources`:** Replaced `Mutex<Account>` in
   `crates/rizzdb-query/src/budget.rs` and `Mutex<MemoryGuard>` in
   `crates/rizzdb-txn/src/verify/mod.rs` with atomic counters (`AtomicUsize` + `OnceLock` error
   latch), split `QueryMemoryPool::try_add_used_no_reclaim` (using `checked_add` instead of
   `saturating_add`) from `try_reclaim_for`, and wired tracked `JsonTape` parsing
   (`normalize_json_tracked`, `shred_json_batch_tracked`, `reconstruct_json_row_tracked`).

### 2026-12-29

Codified an explicit three-tier memory boundary across the workspace, retired struct-level
`// mem-bounded:` boilerplate enforcement, and replaced it with targeted dynamic-allocation
guardrails and adversarial runtime enforcement:

1. **Three-tier memory boundary:**
   - **Tier 1 (`O(N)` data-proportional state):** Query execution buffers, caches, LSM write
     buffers, derived-index preimages/deltas, and large transaction/spill buffers are accounted
     explicitly via `Tracked*` / `Accounting*` / `WorkSlab` / `MemoryManager` / `QueryMemoryPool`
     with fallible growth or spill.
   - **Tier 2 (input- and concurrency-proportional state):** Network frames, SQL parser/AST
     structures, prepared statements, portals, and per-session retained state are bounded by
     explicit budget-scaled global and per-connection hard caps and `Limit` checks rather than
     per-collection allocator wrappers.
   - **Tier 3 (`O(schema)` / `O(levels)` metadata):** Small catalog, plan-shape, schema-width, and
     fixed-level structs remain plain Rust collections without comment-based escape hatches.
2. **Retire `untracked_struct_collections` and `mem_bounded` ratchet:** Struct-level
   `// mem-bounded:` comments silently waived future fields added to an annotated struct, added
   ~350 lines of boilerplate across small metadata types, and missed function-local unclamped
   allocations. Removed `untracked_struct_collections` from `tools/xtask/src/lint/`, removed the
   `mem_bounded` column and ratchet from `tools/xtask/src/health/` and
   `tools/xtask/health-ratchet.json`, and removed all `// mem-bounded:` comments from `crates/`.
   `memory_method_bans` and `byte_estimator_wildcards` remain active.
3. **Expanded dynamic-allocation guardrails (`unbounded_dynamic_allocations`):** Expanded
   `tools/xtask/src/lint/memory_rules.rs` across all data-path crates plus untrusted-input crates
   (`rizzdb-sql`, `rizzdb-wire`) to flag unclamped `with_capacity` (including `String`, `FxSet`,
   `HashSet`), repeat-form `vec![expr; n]` (not list literals `vec![a, b]`),
   `.resize`/`.resize_with`, and collection `.reserve`/`.reserve_exact` calls unless bounded by a
   compile-time constant, `.min`/`.clamp`, a linearly bounded already-resident `.len()`, a
   `Tracked*`/`Accounting*` container, or a narrow `// alloc-bounded: <reason>` marker for verified
   pre-bounded sites.

### 2026-12-28 — [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)

Makes `syn`-based `memory_rules.rs` checks fail-closed on parse errors, catches ident wildcards in byte estimators, and enrolls `Resources` in `REGULATED_TRAITS`.

### 2026-12-28 — [ADR-0120](0120-server-cgroup-aware-resource-auto-sizing-and.md)

Combines `CountingAlloc` live bytes with non-reclaimable cgroup/OS working-set bytes in a 3-tier hysteresis server memory-pressure watchdog.

### 2026-12-28 — [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)

Adds 128 KiB physical `Slab` / `WorkSlab` / `SlabSlice` accounting and gap-free cross-class slab transfers alongside `Tracked*` collections.

### 2026-12-29 — [ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)

Packs batched storage reads directly into `MemoryArbitrator` `WorkSlab`s and updates `xtask`'s audited `unsafe_code` allowlist.
