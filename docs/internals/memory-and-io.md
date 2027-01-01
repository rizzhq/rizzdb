# Memory Management & I/O

RizzDB enforces bounded resident memory and deterministic, fault-injectable I/O across its engine without
relying on an aborting global allocator cap. One lock-free `SharedMemoryLedger` coordinates per-class
`MemoryManager` shares, Rust 1.100 `Allocator` collection wrappers, and 128 KiB physical `Slab`s managed by
`MemoryArbitrator`, while `Vfs`, `FilePool`, and closure-scoped `io_uring` `IoBatch` unify storage I/O
across production Linux, portable `pread`, and deterministic simulation.

See also: [Architecture](architecture.md), [Storage & WAL](storage-and-wal.md),
[Indexes & Segments](indexes-and-segments.md), [Server & Security](server-and-security.md),
[Testing & Verification](testing.md).

## 1. Deterministic I/O, Time & Concurrency Seams

Engine crates never call `std::fs`, OS clocks, `RandomState`, or raw thread spawning directly (enforced by
[`clippy.toml`](../../clippy.toml) and `cargo xtask check-disallowed`; [ADR-0011](../adr/0011-deterministic-io-and-simulation.md),
[ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md)). All implementations enroll in
static `REGULATED_TRAITS` and `FORWARDING_WRAPPERS` conformance checks
([ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)).

| Seam | Production Implementation | Simulation / Verification Implementation |
| --- | --- | --- |
| `Vfs` / `VfsFile` / `VfsReadFile` (`rizzdb-log`) | `StdVfs` (`pread` `ReadPool` + Linux `io_uring` `IoBatch`, `create_preallocated`, `open_confined_backup_dir`, `open_read_only`) | `SimVfs` (512-byte torn sectors, unsynced-dir loss, bit rot, `ENOSPC`, `SimBatchFaults`), `ReadOnlyOverlayVfs` (metered CoW offline verify) |
| `Clock` (`rizzdb-sync`) | Monotonic `StdClock` | `SimClock` (advances only on quiescence), `SimHaltClock` (`before_wait` fast-forward when `SimVfs::halted()`) |
| `Executor` (`rizzdb-txn`) | `WorkerPool` / `ThreadExecutor` | `SeededExecutor` (single-thread seeded stepping), `SimExecutor` (`--cfg shuttle` fibers + `QuiescentScheduler` + `SimNetwork`) |
| Sync primitives (`rizzdb-sync`) | `std::sync` (`EngineMutex`, `EngineCondvar`) | `loom` (weak memory orderings), `--cfg shuttle` (PCT full-engine scheduling, `RIZZDB_SEED`) |

- **Post-fsyncgate durability contract (`StdVfs`):** `StdVfs::create_preallocated` writes real zero blocks
  rather than sparse `ftruncate`. On any `EIO` from `fdatasync`/`fsync` during a WAL commit, the engine
  returns `Error::CommitOutcomeUnknown`, **never** retries `fsync` on the same descriptor (safe against
  Linux `PG_dirty` clearing), immediately poisons the engine (`Error::Poisoned`), and recovers cleanly on
  reopen. `StdVfs::open_confined_backup_dir` confines backup paths via descriptor-relative open
  ([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md)).
- **Deterministic entropy & hash seeding:** `StdVfs::random_u64` and `SimVfs::new_ephemeral()` draw from OS
  CSPRNG (`getrandom`), whereas `SimVfs::new(seed)` is purely deterministic. `EngineInner::from_parts` draws
  one 128-bit `hash_seed: (u64, u64)` from `Vfs::random_u64()`; each statement derives its own 128-bit seed
  via domain-separated `sip_hash_13(engine_seed, stmt_nonce)` (`AtomicU64`), propagating through
  `Resources::hash_seed` so simulated runs yield bit-for-bit identical hash iteration orders.

## 2. Unified `MemoryManager` & `SharedMemoryLedger`

One `MemoryManager` per engine ([`crates/rizzdb-core/src/memory/mod.rs`](../../crates/rizzdb-core/src/memory/mod.rs), [`ledger.rs`](../../crates/rizzdb-core/src/memory/ledger.rs)) coordinates all seven
`MemoryClass`es and the physical slab arbitrator over a single lock-free `SharedMemoryLedger`
([ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md),
[ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)).

### Memory Classes & Default Shares

`MemoryShares::from_budget(total_budget)` partitions `100%` of `total_budget` (`16/16`) into fixed per-class
backpressure caps (overrides stay capped so sums never exceed `total_budget`):

| `MemoryClass` | Default Share | Primary Consumers | Backpressure Mechanism |
| --- | --- | --- | --- |
| `Cache` | `6/16` (37.5%, expands to 90%) | `BlockCache` (`SizeClassSlabCache` + `LruIndex`), `RowCache` | Dynamic hysteresis shrink + LRU eviction |
| `WriteBuffer` | `3/16` (18.75%) | Active/frozen LSM memtables, `KeyLog`, index backfill sort buffers | Writer slowdown + flush stall |
| `IndexDelta` | `2/16` (12.5%) | Derived-index active/frozen signed deltas (`Bitmap`, `JsonBitmap`, `Fulltext`) | Delta freeze + flush stall |
| `Query` | `2/16` (12.5%, or `query_memory_limit`) | `QueryMemoryPool`, operators, portals, `COPY`, `TrackedTlsConn` | Operator spill or `Error::MemoryBudgetExceeded` |
| `ResidentMeta` | `1/16` (6.25%) | Pinned run metadata, `ConflictTable`, `.seg` directories | Eager `ConflictTable` pruning + L0 compaction |
| `TxnSpill` | `1/16` (6.25%) | Write sets, `IdSpillBuffer`, `RowSpillBuffer`, row-lock entries | Shared `TxnSpill` spill trigger ([ADR-0081](../adr/0081-large-transactions-are-wal-chunks-with-a-commit.md)) |
| `MaintenanceRecovery` | `1/16` (6.25%) | `FlushJob`, `Compaction`, `BulkKeySorter`, WAL replay buffers | Fair-share buffer scaling + `ConsumerGuard` |

### Four Disjoint Byte Domains & Lock-Free Accounting

`SharedMemoryLedger` partitions every live engine byte into four pairwise-disjoint domains under one atomic
`total_used <= total_budget` CAS gate (also honoring `fail_allocations`, `oom_failpoint`, and
`soft_process_limit`):

1. **Non-arbitrator non-cache classes:** `used[c]` for `c != Cache`.
2. **Arbitrator non-cache slabs:** `arb_non_cache_used` (`WorkSlab` for `QueryWork` + `WriteBuffer` slabs;
   exposed in `MemorySnapshot::slab_non_cache_used`).
3. **Non-arbitrator caches:** `non_arb_cache_used` (`BlockCache` `LruIndex` + `RowCache`).
4. **Arbitrator cache buckets:** `CacheSlab + CacheMeta + CacheLarge` inside `SizeClassSlabCache`.

`used[Cache]` equals `(3) + (4)`, `non_cache_used()` equals `(1) + (2)`, and `total_used` equals
`(1) + (2) + (3) + (4)` — eliminating double-counting and `.max(...)` approximations. All counters
(`used[]`, `total_used`, `MemorySlot::current`) are signed `AtomicI64` updated with unconditional
`fetch_add`/`fetch_sub` (clamped `>= 0` only on read), preventing concurrent subtraction loss.

- **Zero lock ranks on reserve/drop:** `MemoryGuard` (`try_grow`), `MemorySlot`, and `ConsumerGuard`
  (`fair_budget() = share(class) / active.max(1)` for concurrent spillers/maintenance) use lock-free atomics
  only, safe inside `CommitSection`, `Drop`, and `loom`/`shuttle`
  ([ADR-0019](../adr/0019-lock-hold-invariant.md)).
- **Serialized, non-reentrant reclamation:** When a bounded reservation or `WorkSlab` claim hits
  `total_budget` or `soft_process_limit` while evictable cache exists, `try_reclaim_for_class` /
  `MemoryArbitrator` invokes `reclaim_hook` outside accounting locks (guarded by `!in_commit_section()`).
  Concurrent reclaimers serialize via leaf `reclaim_owner` + `reclaim_cv` while same-thread re-entrancy
  returns immediately; over-share requests fail without evicting warm caches.
- **Bounded vs. mandatory reservations:** `read_blob_metered`
  ([ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)) and query/spill paths use bounded
  `reserve_hard` / `try_claim_bounded`; `reserve_mandatory` is audited strictly for startup/recovery.

## 3. Per-Collection `Allocator` Wrappers & Memory Boundary

RizzDB uses Rust `1.100`'s `std::alloc::Allocator` trait in
[`alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs), [`collections.rs`](../../crates/rizzdb-core/src/memory/collections.rs), [`accounting_vec.rs`](../../crates/rizzdb-core/src/memory/accounting_vec.rs), [`drift.rs`](../../crates/rizzdb-core/src/memory/drift.rs)
([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)):

- **Audited `unsafe` surface:** Only two modules in the workspace permit `#![allow(unsafe_code)]` (enforced
  by `cargo xtask check-disallowed`): [`crates/rizzdb-core/src/memory/alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs) (custom allocators +
  `TrackedUtf8::as_str`) and [`crates/rizzdb-log/src/vfs/io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs) (`sq.push`). Every `unsafe` block
  carries a `SAFETY:` comment and never unwinds across allocator boundaries.
- **Allocator wrappers:**
  - `AccountingAlloc` (`AccountingVec<T>`, `AccountingBuf`): delegates to `Global`, accounting exact
    `Layout::size()` deltas on `allocate`/`grow`/`shrink`/`deallocate` for eviction/backpressure classes
    (`Cache`, `WriteBuffer`).
  - Private `BoundedAlloc`: enforces lock-free `try_claim_lock_free` / `release_lock_free` (never acquiring
    locks or triggering cache eviction inside `Allocator`) and returns `Err(AllocError)` on cap breach.
    Exposed only through fallible safe wrappers — `TrackedVec<T>`, `TrackedBuf`, `TrackedString`,
    `TrackedHashMap<K, V>`, `TrackedHashSet<K>` (fixed-seed `FxHasher::folded()` open addressing with
    OOM-safe rollback), and `TrackedArc<T>` — whose `try_reserve`/`try_push` invoke
    `Resources::try_reclaim_for` outside the allocator retry boundary before returning
    `Error::MemoryBudgetExceeded` ([ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)).
  - Deterministic `FxMap`/`FxSet` ([`rizzdb-core/src/hash.rs`](../../crates/rizzdb-core/src/hash.rs)) replace `std::collections::HashMap`,
    `HashSet`, and `RandomState` workspace-wide.
- **Calibrated third-party wrappers:** Third-party crates are wrapped rather than forked:
  - `TrackedRoaring` ([`crates/rizzdb-index/src/tracked_roaring.rs`](../../crates/rizzdb-index/src/tracked_roaring.rs)): pairs `RoaringBitmap` with a
    `MemoryGuard` driven by `roaring_heap_bytes` (`40 B` container slot with `1.25×` midpoint factor, halved
    `n_bytes_array_containers`, run/bitset stores — calibrated within `[0.80×, 1.35×]` under `CountingAlloc`)
    plus pre-deserialization header validation (`validate_roaring_and_estimate_heap`).
  - `TrackedTlsConn` ([`crates/rizzdb-server/src/wire/mod.rs`](../../crates/rizzdb-server/src/wire/mod.rs)): reserves `TLS_CONN_ESTIMATED_BYTES = 7,680 B`
    against `MemoryClass::Query` before allocating `rustls::ServerConnection`.
- **Observability & drift verification:**
  - `CountingAlloc<A = System>`: zero-overhead `GlobalAlloc` tracking exact live bytes, cumulative
    `alloc_count`, resettable `peak`, optional one-shot `set_cap` (disarms on trigger so abort diagnostics
    allocate), and deterministic `set_fail_after(k)` OOM injection. Installed in `rizzdb-server` and
    `rizzdb-bench`.
  - `QueryAllocScope` + `QueryAllocPauseGuard`: thread-local per-query `alloc_bytes` / `alloc_count` /
    `peak_live_bytes` (pausing across shared cache paths), surfaced in `EXPLAIN ANALYZE` and diagnostics.
  - `MemoryDriftTracker`: lock-free `(allocated - baseline) - reserved` drift tracker with re-arming
    watermark (`DEFAULT_DRIFT_THRESHOLD_BYTES = 64 MiB`).
- **Three-tier memory boundary & static lints:**
  - **Tier 1 (`O(N)` data-proportional):** query buffers, caches, write buffers, index deltas, spill buffers
    — accounted via `Tracked*`/`Accounting*`/`WorkSlab`/`MemoryManager` with fallible growth or spill.
  - **Tier 2 (input/concurrency-proportional):** wire frames, SQL AST/parser, prepared statements, portals,
    session state — bounded by budget-scaled hard caps and `Limit` checks.
  - **Tier 3 (`O(schema)`/`O(levels)` metadata):** catalog, plan shapes, fixed-level structs — plain
    collections.
  - `cargo xtask check-disallowed` ([`memory_rules.rs`](../../tools/xtask/src/lint/memory_rules.rs), fail-closed on parse errors) bans
    `MemoryManager::{unlimited,new}` and `QueryMemoryPool::new` in production, forbids `_ =>` / ident
    wildcards in `*_bytes` estimators, and flags unclamped dynamic allocations (`with_capacity`,
    `vec![x; n]`, `resize`, `reserve`) across data-path and untrusted-input crates unless bounded or marked
    `// alloc-bounded: <reason>`. The `N`-vs-`4N` Drift Oracle asserts `delta_tracked >= 0.75 * delta_actual`
    and zero post-drop leak across all `DataType`s.

## 4. Dynamic Physical Slab `MemoryArbitrator`

`MemoryManager` embeds `Arc<MemoryArbitrator>` ([`crates/rizzdb-core/src/memory/arbitrator.rs`](../../crates/rizzdb-core/src/memory/arbitrator.rs)), managing
fixed `DEFAULT_SLAB_BYTES = 128 KiB` physical `Slab`s (`Box<[u8]>`, fallibly allocated via
`try_reserve_exact`, never resized) ([ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)):

- **Ownership & zero-copy handles:** `SlabOwner` tracks `CacheSlab`, `QueryWork`, and `WriteBuffer`. RAII
  `WorkSlab`s back query operators, write buffers, and `IoBatch` reads; refcounted `SlabSlice`
  (`Arc<Slab> + offset/len`) gives zero-copy pinned views outside locks. Gap-free transfers
  (`WorkSlab::transfer_to`, `into_cache_slab`, `claim_from_cache_slab`) move accounting between classes
  atomically at 100% occupancy without releasing bytes to contending callers.
- **Free-slab recycling:** `FreeSlabPool` recycles freed slabs under an O(1) leaf mutex capped at
  `max(total_budget / slab_bytes, 4)`; excess slabs and `trim_free_list()` drops run iteratively **outside**
  the mutex (unlock-before-free).
- **Dynamic cache hysteresis:** Default `work_reserve` is `total_budget / 10` (10%), allowing idle evictable
  caches to expand to `90%` of `total_budget`. Rising non-cache pressure shrinks `cache_target` immediately
  (`0 ns` rise latency, yielding cache in `< 5 ms`); falling non-cache usage lowers `high_water` only when
  both `3/4` hysteresis (`actual == 0` or `actual < (high_water / 4) * 3` and
  `actual + slab_bytes <= high_water`) and `DEFAULT_RELEASE_DELAY_NANOS = 50 ms` (via `MonotonicNanosHook`
  wired to `Clock`/`SimClock`) have elapsed.
- **Formal verification:** All accounting executes directly on the `#![no_std]` `ArbitratorAccounting`
  kernel under an O(1) leaf mutex with exact disjoint `ExternalUsage { non_cache_bytes, cache_bytes }` from
  `SharedMemoryLedger` — verified 1:1 by unbounded `cargo kani` induction in
  [`crates/rizzdb-core/src/verify_kani.rs`](../../crates/rizzdb-core/src/verify_kani.rs)
  ([ADR-0118](../adr/0118-offline-cargo-kani-formal-verification-scope-and.md)).

## 5. `SizeClassSlabCache` & Unified `BlockCache` / `RowCache`

Raw storage byte caching and decoded LRU caching share two building blocks
([ADR-0122](../adr/0122-sizeclassslabcache-and-unified-blockcache.md),
[ADR-0014](../adr/0014-lsm-row-store.md)):

- **Bitmapped 128 KiB slab cache ([`crates/rizzdb-lsm/src/slab_cache/`](../../crates/rizzdb-lsm/src/slab_cache/)):**
  - `SlabSlotBitmap` ([`crates/rizzdb-core/src/memory/slab_bitmap.rs`](../../crates/rizzdb-core/src/memory/slab_bitmap.rs), Kani-verified) partitions each 128 KiB
    `Slab` into one of `NUM_SIZE_CLASSES = 5` power-of-two slot sizes (`4, 8, 16, 32, 64 KiB` — `32..=2`
    slots per slab) tracked by one `u32` bitmap (`trailing_zeros` O(1) alloc/free, zero compaction copies).
  - `SizeClassSlabCache` shards across up to `DEFAULT_SLAB_CACHE_SHARDS = 32` shards (auto-sized so each
    shard fits all 5 classes on small budgets), with O(1) per-class free-slab lists and an
    empty-unpinned-slab list for instant cross-class reformatting, plus a bounded `Large` overflow tier
    (`len > 64 KiB`, `Arc<[u8]>`, capped at half the shard target when holding `>= 2` slabs).
  - **Zero-copy `SlabPin`:** Pinning unlinks the slab from its free list and returns `SlabPin`
    (`Deref<Target = [u8]>`). `SlabPin::drop` drops its `Arc<Slab>`/`Arc<[u8]>` **before** re-locking the
    shard to decrement `pin_count` and re-link the slab, keeping `Arc::get_mut` safe with zero `unsafe`.
  - **Two-stage `SlabShard::insert` & unlock-before-free:** Backing preparation (`PreparedBacking`) and
    evictions finish before allocating any `EntryId`; post-eviction verification checks fallible
    `try_reserve` and `sync_meta_charge` (enforcing `cache_target_with_ext`) before infallible commit.
    Evicted/retired payloads drop outside shard locks via stack-inline `DeferredDrops` (8 slabs + 8 large
    entries inline, fallible overflow). Debug builds poison freed/reformatted slots with `0xFF`.
    `evict_namespace` invalidates by `FileId` or `TableId` (`evict_on_unpin` if pinned).
- **Unified `LruIndex<K, V>` ([`slab_cache/lru.rs`](../../crates/rizzdb-lsm/src/slab_cache/lru.rs)):** Both 16-shard `BlockCache` ([`rizzdb-lsm/src/cache.rs`](../../crates/rizzdb-lsm/src/cache.rs),
  caching lazy `Block`s with growing reconciled charges, `CheckedChunk`s, `Custom` `.seg` blocks, and `Meta`)
  and `RowCache` ([`rizzdb-store/src/lsm/row_cache.rs`](../../crates/rizzdb-store/src/lsm/row_cache.rs)) delegate to one intrusive O(1) `LruIndex` returning
  evicted values for drop outside shard locks. `BlockCache` embeds `Arc<SizeClassSlabCache>` sharing
  `MemoryManager::arbitrator()`; `set_effective_capacity` shrinks `LruIndex` shards first and bounds
  `SizeClassSlabCache` to the remaining capacity, while `available_cache_target_bytes` subtracts disjoint
  non-arbitrator cache bytes.

## 6. Unified Bounded `FilePool`

`rizzdb_log::FilePool` ([`crates/rizzdb-log/src/file_pool.rs`](../../crates/rizzdb-log/src/file_pool.rs)) bounds open OS read file descriptors
engine-wide across `.run`, `.seg`, `.blb`, and temporary spill files (`txn-spill-*.tmp`, `query-spill-*.tmp`)
([ADR-0106](../adr/0106-unified-bounded-filepool-shared-across-run-and.md)):

- **Unified keys & strict capacity:** Keyed by `FileKey::{Typed { id, kind }, Named(Arc<str>)}` under one
  `capacity` (`DEFAULT_MAX_OPEN_RUNS = 512`, tiny test cap `8`), sharded across `min(capacity, 16)` shards
  summing strictly to `capacity`. Open FDs never exceed `capacity` plus reads actively in flight.
- **O(1) LRU & singleflight reopen:** Each shard keeps an intrusive doubly-linked list over `Vec<Node>` +
  `FxMap`. Concurrent misses on one key coalesce on a per-shard `Condvar` with an RAII leader drop guard so
  `Vfs::open_read` and length validation (`expected_len` for `.run`/`.seg`; `get_unverified_len` for `.blb`;
  `get_named` for spills) run outside the shard lock and panics never deadlock followers. Evicted/forgotten
  `Arc<dyn VfsReadFile>` handles drop outside locks.
- **Wiring & retirement:** `RunFiles` (`rizzdb-lsm`), `SegmentFile::Pooled` (`rizzdb-index` via
  `SegmentCache::file_pool`), `VfsBlobReader::with_pool` (`rizzdb-log`), and all `rizzdb-txn` spill readers
  share one `Arc<FilePool>`. Every drop/GC/retirement path calls `pool.forget` / `pool.forget_named` before
  removal ([ADR-0036](../adr/0036-manifest-edit-log.md)). `cargo xtask health --check` ratchets
  `direct_vfs_handles` per subsystem to block raw opens.

## 7. Closure-Scoped `io_uring` `IoBatch` Over `WorkSlab`s

Multi-block, multi-file storage reads use closure-scoped batched I/O
([`batch.rs`](../../crates/rizzdb-log/src/vfs/batch.rs), [`io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs),
[ADR-0123](../adr/0123-closure-scoped-io-uring-iobatch-over-workslabs.md)):

- **Borrow-checked `IoBatch` API:** `VfsReadFile::read_batch_unordered` accepts `&mut [IoReadSlot<'_>]` and
  `&mut dyn FnMut(usize, Result<usize>) -> ControlFlow<()>` returning `Result<IoBatchSummary>`, reading
  directly into caller-borrowed `&mut [u8]` slices with unordered completions. `read_batch_into_slabs` packs
  multi-run/multi-segment spans into caller-owned `WorkSlab`s with zero per-read `Vec<u8>` allocations
  (chunking waves above slab capacity; falling back to `read_at` for single spans `> slab_bytes`). For
  `read_many`/`read_many_files`, `StdFile` retains a lazy 16-thread `pread` `ReadPool` (caller participates
  to prevent deadlock).
- **Linux `io_uring` backend (pure-Rust `io-uring = "0.7"`):**
  - **Capability probe & fallback:** Probes `IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN`
    (verifying `IORING_FEAT_NODROP` and submitting one `Nop` SQE to test kernel/seccomp policy), then basic
    `IoUring::new(128)`, permanently falling back to `pread` on `EPERM`/`ENOSYS`/`EMFILE`/non-Linux or
    re-entrant borrow.
  - **Ring sizing & `IOSQE_ASYNC`:** `RING_ENTRIES = 128` (`CQ = 256`), `MAX_IN_FLIGHT = 64` (reserving half
    the ring for cancel SQEs). Sets `IOSQE_ASYNC` conditionally on buffered reads
    (`remaining > 4 || len >= ASYNC_SIZE_THRESHOLD`, `32 KiB`) to parallelize large reads without penalizing
    small page-cache hits.
  - **Memory & FD safety invariants:** `ActiveBatch::drop` enforces a **2-CQE cancel-and-drain barrier** on
    early `ControlFlow::Break(())` or unwind, issuing `IORING_OP_ASYNC_CANCEL` for every in-flight read and
    reaping both read and cancel CQEs before returning/unwinding. `user_data` encodes
    `(CANCEL_BIT | batch_gen | slot_gen | slot_idx)` with non-zero `batch_gen` and poison sentinel
    `0x5A5A_5A5A_5A5A_5A5A`. Two-phase bounded CQE drain (`CQE_DRAIN_BATCH = 64`) copies CQEs to a stack
    buffer and advances the CQ head (Phase A, infallible) before EOF disambiguation (`res == 0` verified via
    `pread`) and callbacks (Phase B), retrying `EINTR`/`EAGAIN`/`EBUSY` and resubmitting partial short reads.
    `StdFile`'s `FdDrainBarrier` (`AtomicUsize` + `Condvar`) blocks `Drop` until all in-flight SQEs complete.
- **`SimVfs` parity:** `SimVfs::set_batch_faults(SimBatchFaults)` deterministically injects reordered
  completions, short reads, `EAGAIN`/`EINTR` retries, and mid-batch `ControlFlow::Break(())` using
  `SimVfs`'s seeded RNG; `CheckedReadFile` and `ReadOnlyOverlayVfs` forward `read_batch_unordered`.

## 8. Cgroup Auto-Sizing, Pressure Watchdog & Process Telemetry

Host/container adaptation and OS telemetry live strictly in `rizzdb-server`
([`system.rs`](../../crates/rizzdb-server/src/system.rs), [`pressure.rs`](../../crates/rizzdb-server/src/pressure.rs)), keeping the engine core deterministic
([ADR-0011](../adr/0011-deterministic-io-and-simulation.md),
[ADR-0110](../adr/0110-event-driven-server-runtime-pre-auth.md)):

- **Cgroup-aware CLI auto-sizing:** Detects `effective_memory = min(host_mem_total, cgroup_memory_limit)`
  (walking cgroup v2 `memory.max` ancestors or cgroup v1 `memory.limit_in_bytes` via
  `/proc/self/{cgroup,mountinfo}`) and `effective_cpus = min(host_cpus, cgroup_cpu_quota, cpuset_cpus)`.
  Applied in the `rizzdb-server` CLI only (`Server::start` stays deterministic): omitting
  `--memory-budget-mb` sets `60%` of `effective_memory` (floor 32 MiB); omitting `--soft-memory-limit-*`
  sets `80%` of `effective_memory`; omitting `--workers` sets `floor(effective_cpus).clamp(1, 4)`. Explicit
  flags always override.
- **Non-reclaimable working-set formula:** Matches Kubernetes cAdvisor (never raw `memory.current` or
  `VmRSS`): cgroup v2 `memory.current - inactive_file` (fallback `anon + (kernel - slab_reclaimable)`),
  cgroup v1 `memory.usage_in_bytes - total_inactive_file` (fallback `total_rss`/`rss`), or non-cgroup Linux
  `RssAnon` from `/proc/self/status`.
- **Three-tier memory-pressure watchdog ([`pressure.rs`](../../crates/rizzdb-server/src/pressure.rs)):** Evaluates
  `effective_pressure = max(live_allocated_bytes, os_working_set_bytes)` against `soft_memory_limit_bytes`
  with 5% downward hysteresis on every tier:
  1. **Soft (`>= 80%` enter / `< 75%` exit):** Runs `MemoryManager::reclaim()` +
     `MemoryArbitrator::trim_free_list()` with `evict_cooldown` (default `100 ms`).
  2. **High (`>= 90%` enter / `< 85%` exit):** Rejects newly admitted queries with SQLSTATE `53200` while
     letting `COMMIT`, `ROLLBACK`, `ROLLBACK TO SAVEPOINT`, `RELEASE SAVEPOINT`, `DEALLOCATE`, `DISCARD`,
     and `CLOSE ALL` proceed to release locks and memory.
  3. **Critical (`>= 100%` enter / `< 95%` exit):** Cancels the single heaviest active query whose live
     attribution `max(Statement::charged, QueryAllocStats::live_bytes) >= min_cancel_bytes` (default
     `clamp(soft_limit / 16, 64 KiB, 1 MiB)`) with `CancelKind::MemoryPressure` (SQLSTATE `53200`,
     [ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)) under `cancel_cooldown` (default
     `250 ms`), preventing cancellation spirals over retained glibc arenas.
- **Stateless Prometheus `/metrics` & `/metrics.json`:** Exports `process_*` (`start_time_seconds`,
  `cpu_{user_,system_,}seconds_total`, `resident_memory{_peak,}_bytes`, `{open,max}_fds`, `threads`),
  `rizzdb_runtime_{cpu_limit,memory_limit_bytes,cgroup_memory_bytes,info}`, 5 s-cached `data_dir` metrics
  via `rustix::fs::statvfs` (`rizzdb_storage_disk_{total,available}_bytes`,
  `rizzdb_storage_db_{total,data,wal,index,other}_bytes`, `rizzdb_storage_db_files`), per-class
  `rizzdb_memory_*` gauges (`used`, `peak`, `share`, `process_allocated_bytes`, `untracked_bytes`,
  `working_set_bytes`), and watchdog counters (`rizzdb_memory_pressure_level`,
  `rizzdb_memory_pressure_{evictions,rejections,cancellations}_total`). No mutable CPU % deltas or history
  ring buffers exist.
