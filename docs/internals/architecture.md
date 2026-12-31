# RizzDB Architecture

RizzDB is a single-node transactional database written in safe Rust (`#![deny(unsafe_code)]`, with
the sole audited exception of the custom `Allocator` / `CountingAlloc` module in
`crates/rizzdb-core/src/memory/alloc.rs`). It unifies OLTP, columnar analytics, faceted bitmaps,
and BM25 full-text search over one MVCC engine.

## 1. Core Invariants

1. **Logical commits, single authoritative physical store:** Every table picks `row` or `column`
   LSM storage once at `CREATE TABLE`; data is never duplicated into separate OLTP/OLAP stores.
   Secondary indexes are derived structures maintained from the same commit stream.
2. **Strict snapshot equivalence:** Primary-key lookups, row/column scans, ordered/bitmap/JSON/FTS
   indexes, and virtual `pg_catalog` views all read the same MVCC snapshot, including uncommitted
   read-your-writes.
3. **By-construction bounded memory & evictable state:** Resident memory is enforced by one signed
   `MemoryManager` via per-collection Rust 1.100 `Allocator` wrappers (`TrackedVec`, `TrackedBuf`,
   `AccountingVec`/`AccountingBuf`), `ConsumerGuard` fair budgeting across concurrent spillers, and
   `CountingAlloc`-calibrated guards for third-party crates (`TrackedRoaring`, `TrackedTlsConn`);
   caches evict under pressure, blocking query operators and large transaction write sets spill to
   disk, and `rizzdb-server` exposes live drift (`rizzdb_memory_untracked_bytes`) plus per-query
   `QueryAllocScope` stats in `EXPLAIN ANALYZE`.
4. **Deterministic seams:** Storage I/O (`Vfs`), time (`Clock`), and background scheduling
   (`Executor`) are injectable traits, so crash simulation, fault injection, and deterministic
   concurrency schedules run directly over production engine code.

*Design rationale:* [ADR-0011](../records/adr/0011-deterministic-io-and-simulation.md),
[ADR-0028](../records/adr/0028-counting-allocator-for-rizzdb-memory.md),
[ADR-0035](../records/adr/0035-resident-projections-retired.md),
[ADR-0088](../records/adr/0088-unified-memorymanager-for-engine-query-txn-spill.md),
[ADR-0113](../records/adr/0113-per-collection-rust-1-100-allocator-integration.md).

## 2. Crate Layering

Production crates form an acyclic DAG enforced by `cargo xtask check-disallowed`:

```mermaid
flowchart TB
    server["rizzdb-server (pgwire, TLS/SCRAM, probes, /metrics)"] --> facade["rizzdb (embedded facade)"]
    server --> query["rizzdb-query (SQL entry, DDL, pg_catalog, COPY)"]
    facade --> query
    query --> exec["rizzdb-exec (planner, optimizer, vectorized exec)"]
    query --> sql["rizzdb-sql (lexer, parser, binder, typed IR)"]
    query --> txn["rizzdb-txn (Engine, MVCC, group commit, DDL, backup)"]
    exec --> funcs["rizzdb-funcs (scalar built-ins, array/JSON helpers, Thompson NFA regex)"]
    exec --> sql
    exec --> txn
    funcs --> core["rizzdb-core (types, values, schema, Batch, MemoryManager)"]
    sql --> core
    txn --> seg["rizzdb-seg (SegmentedIndexStore, SegmentFamily, build/lifecycle/recovery)"]
    txn --> store["rizzdb-store (LsmAuthority, TableReader, BlobCatalog)"]
    txn --> index["rizzdb-index (ordered, bitmap, JSON bitmap, FTS .seg)"]
    txn --> sync["rizzdb-sync (loom/shuttle, lock ranks, Clock)"]
    seg --> store
    seg --> index
    seg --> sync
    store --> lsm["rizzdb-lsm (row/column runs, encodings, compaction)"]
    store --> funcs
    store --> sync
    index --> funcs
    index --> sync
    lsm --> log["rizzdb-log (Vfs, SimVfs, WAL, Manifest, Checkpointer)"]
    lsm --> wire["rizzdb-wire (Tier-1 pure no_std wire decoders & MVCC kernels)"]
    index --> wire
    log --> wire
    sync --> log
    log --> core
```

| Crate | Responsibility |
| --- | --- |
| `rizzdb-wire` | Tier-1 pure `#![no_std]` (zero `alloc`, zero OS I/O, panic-free) zero-copy wire decoders (`.run`, `.seg`, WAL headers/frames, `BloomView`) and pure MVCC version-retention kernels. Minimal surface for `cargo-kani` formal verification. |
| `rizzdb-core` | Tier-2 `#![no_std]` + `alloc` (`--no-default-features`, with `std` hooks gated behind `feature = "std"`): IDs (`TableId`, `ColumnId`, `RowId`, `Timestamp`, `TxnId`), logical/physical types, schemas, key encoding, columnar `Batch`, pure-Rust streaming + flat-tape JSON, `Resources`, `MemoryManager`, dynamic physical slab `MemoryArbitrator` (`WorkSlab`/`SlabSlice`), lock-free `MemoryDriftTracker`, and custom `Allocator` wrappers (`TrackedVec`/`TrackedBuf`/`CountingAlloc`/`QueryAllocScope`). Zero production dependencies. |
| `rizzdb-log` | `Vfs`/`StdVfs`/`SimVfs`, closure-scoped `IoBatch` (Linux `io_uring` over `WorkSlab`s with `pread` fallback and `SimVfs` parity), CRC-32C framing, logical WAL, versioned manifest edit log, `Checkpointer`, file-id leases, crash recovery primitives. |
| `rizzdb-sync` | `loom`/`shuttle` sync switch, lock ranks, `Clock` seam, published-root cell, commit stream. |
| `rizzdb-lsm` | Immutable row/key/ordered-index/columnar `.run` formats, typed encodings (RLE, LZ4, FSST, delta), Bloom filters, `SizeClassSlabCache` (`BlockCache`), batched `IoBatch` multi-run reads, bounded `FilePool`, flush & leveled compaction. |
| `rizzdb-store` | `LsmAuthority`, narrow `TableReader`/write/GC/durability traits, `RowCache` on `SizeClassSlabCache`, out-of-row `BlobCatalog` (`.blb` up to 1 GiB), and test-only `RefAuthority` oracle. |
| `rizzdb-index` | Ordered-index keys and manifest-registered `.seg` segment formats, batched `IoBatch` segment reads, bounded signed deltas, merges, and evaluators for roaring-bitmap facets, JSON path bitmaps, and 64-bit BM25 FTS. |
| `rizzdb-seg` | Derived-segment orchestration (`SegmentedIndexStore<F>`, `SegmentFamily`, `DerivedIndexStore`, `BlockCacheAdapter`), parallel/spilling base segment builds, background flush/merge/GC lifecycle, checkpoint staging, and crash-recovery replay (`RecoveredSegMap`). |
| `rizzdb-txn` | `Engine`, `Txn`, `ReadTxn`, `SnapshotRegistry`, `ConflictTable`, `RowLockTable`, group commit, unified `WriteOverlay`, staged transactional DDL, maintenance `Executor`, online backup, and bulk load. |
| `rizzdb-sql` | Tier-2 `#![no_std]` + `alloc` pure SQL frontend (bounded parser, `SqlBinder`, `TypeCoercer`, `BindScope`, `SlotId` IR). AST stays private to this crate; types are final after binding. |
| `rizzdb-funcs` | Pure scalar SQL function library (`SCALAR_FUNCTIONS`, `PURE_INFALLIBLE_SCALARS`, string/math/temporal/JSON/array built-ins) and linear-time Thompson NFA POSIX regex engine. Depends only on `rizzdb-core`. |
| `rizzdb-exec` | Unified relational algebra, staged optimizer, cost-based access-path selection, vectorized push/pull operators, spilling sort/agg/Grace hash join, windows, set ops, `WITH RECURSIVE`, DML, and `EXPLAIN`. |
| `rizzdb-query` | Public SQL entry (`execute_sql*`, `PreparedSql`), `SqlSession` & 4-state `GucStack`, DDL/sequence execution, `COPY`, and virtual `pg_catalog`/`information_schema`. |
| `rizzdb` / `rizzdb-server` | Minimal-dependency embedded Rust facade and standalone PostgreSQL v3.0 server (event-driven reactor, `SCRAM-SHA-256-PLUS`, TLS, streaming portals, `SIGTERM` drain, `/healthz`/`/readyz`/`/metrics`, offline `verify`). |

Exploratory research prototypes under `experimental/` are isolated from production builds (see
[`experimental/README.md`](../../experimental/README.md)). The interactive showcase app lives under
`demo/{shop,web}` and connects to `rizzdb-server` strictly over `pgwire`.

*Design rationale:* [ADR-0041](../records/adr/0041-foundation-crate-and-index-crate.md),
[ADR-0050](../records/adr/0050-minimal-runtime-dependency-surface-and-optional.md),
[ADR-0091](../records/adr/0091-move-lsm-authority-into-rizzdb-store-and-make.md),
[ADR-0121](../records/adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md),
[ADR-0122](../records/adr/0122-sizeclassslabcache-and-unified-blockcache.md),
[ADR-0123](../records/adr/0123-closure-scoped-io-uring-iobatch-over-workslabs.md).

## 3. Data Model, MVCC & Commit Path

- **Type separation:** Logical SQL types map onto a compact set of order-preserving physical types
  (`I16`, `I32`, `I64`, `I128`, `F32`, `F64`, `Bool`, `Text`, `Json`, `Bytes`, binary `Array(T)`).
  Columns carry stable `ColumnId`s so `ADD`/`DROP`/`RENAME COLUMN` never rewrites existing runs.
- **Row identity:** Every row has a monotonic `RowId`. Primary keys (optional; single or composite)
  are catalog-owned ordered unique indexes (`Tree::Index`).
- **Snapshot Isolation + FCW:** A single commit sequencer assigns monotonic commit timestamps.
  `SnapshotRegistry` tracks active pins and exposes two GC horizons: a *visibility horizon* (for
  version pruning) and a *conflict horizon* (for `ConflictTable` retention). Read-write transactions
  carry a configurable pin-age cap (default 15 min) to prevent unbounded garbage buildup.
- **Row locks & deadlock detection:** `SELECT ... FOR UPDATE/SHARE` acquires row locks in
  `RowLockTable` with `NOWAIT`/`SKIP LOCKED`, `lock_timeout`, and lazy `WaitGraph` cycle detection.
- **Read-your-writes & chunked commits:** `WriteOverlay` unifies in-memory and spilled transaction
  writes. Large transactions spill WAL chunks directly to L0 and commit with a single commit frame;
  derived index deltas are prepared outside the global commit lock so lock hold time stays minimal.
- **Transactional DDL:** DDL mutates a staged catalog overlay inside the transaction (including
  constraints, FK actions, and persisted object comments) and commits atomically with interleaved
  DML in one WAL frame.

*Design rationale:* [ADR-0006](../records/adr/0006-snapshot-registry-and-gc-horizon.md),
[ADR-0017](../records/adr/0017-conflict-table-and-two-horizons.md),
[ADR-0060](../records/adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md),
[ADR-0081](../records/adr/0081-large-transactions-are-wal-chunks-with-a-commit.md),
[ADR-0082](../records/adr/0082-row-locks-in-a-lock-table-of-the-transaction.md),
[ADR-0102](../records/adr/0102-unified-transaction-write-overlay-for-spilled.md),
[ADR-0132](../records/adr/0132-catalog-wal-v15-persisted-object-comments-and-fk.md).

## 4. Storage, Derived Indexes & Crash Recovery

- **Authoritative LSM storage (`rizzdb-lsm`, `rizzdb-store`):** Tables write to a delta memtable
  and flush immutable `.run` files (row-oriented or compressed columnar with zone maps and
  shredded JSON subcolumns). Non-key values above `inline_value_threshold` (default 4 KiB, up to
  1 GiB) are stored in chunked CRC-32C `.blb` blob files.
- **Derived indexes (`rizzdb-index`, `rizzdb-seg`):**
  - *Ordered indexes:* LSM key runs supporting column and immutable expression keys, optional
    partial predicates, prefix/range scans, and `ORDER BY ... LIMIT` pushdown.
  - *Bitmap / facet, JSON path bitmap, and BM25 FTS:* Manifest-registered immutable `.seg` segments
    with bounded in-memory signed deltas, Block-Max WAND posting evaluation, and exact MVCC rechecks
    so crash recovery never requires full index rebuilds.
- **On-disk files & recovery:** A database directory contains `LOCK`, `MANIFEST-*` (versioned edit
  log), `wal-*.log` (logical WAL), `*.run`, `*.seg`, and `*.blb` — all framed with magic headers
  and CRC-32C checksums. On startup, recovery loads the latest valid manifest, replays committed
  WAL frames past the checkpoint LSN, drops uncommitted chunked writes, and quarantines/removes
  unreferenced orphans.
- **Maintenance, backup & verification:** Change-driven background workers flush, compact, and GC
  obsolete files safely around pinned snapshots. Online `BACKUP TO` holds a `FileHold` and writes
  `MANIFEST-*` last. Online `VERIFY DATABASE`, offline copy-on-write `rizzdb-server verify`, and
  rate-limited background scrubbing validate checksums and cross-structure invariants.

*Design rationale:* [ADR-0036](../records/adr/0036-manifest-edit-log.md),
[ADR-0053](../records/adr/0053-unified-rz-on-disk-magic-headers-and-format.md),
[ADR-0083](../records/adr/0083-derived-indexes-are-manifest-registered-segments.md),
[ADR-0089](../records/adr/0089-out-of-row-blob-storage-for-large-values.md),
[ADR-0101](../records/adr/0101-read-only-offline-verify-via-copy-on-write-vfs.md),
[ADR-0107](../records/adr/0107-unified-segmentedindexstore-and-retryable.md),
[ADR-0131](../records/adr/0131-partial-and-expression-ordered-indexes-ir-purity.md).

## 5. Query Pipeline & Execution

Every statement flows through one path:

1. **Parse & bind (`rizzdb-sql`):** Bounded iterative parser and unified `SqlBinder`/`TypeCoercer`
   produce a typed `SlotId` IR with explicit `Param` nodes.
2. **Plan & optimize (`rizzdb-exec`):** Builds one logical relational algebra and runs fixed
   optimizer stages (simplification, decorrelation, predicate/limit pushdown, projection pruning,
   cost-based access-path selection across PK/ordered/bitmap/JSON-bitmap/FTS scans). Engine-scoped
   plan and write-template caches avoid replanning hot statements.
3. **Vectorized execution (`rizzdb-exec`):** Operators exchange columnar `Batch`es under an
   explicit `QueryCtx` (memory reservation, deadline, cancellation flag — no thread-locals).
   Blocking operators spill to CRC-framed temp files when memory reservations fill; portals stream
   incrementally to `pgwire`.

*Design rationale:* [ADR-0062](../records/adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md),
[ADR-0079](../records/adr/0079-one-logical-plan-algebra-staged-optimizer-and.md),
[ADR-0080](../records/adr/0080-explicit-query-context-one-memory-reservation.md),
[ADR-0103](../records/adr/0103-engine-scoped-sql-plan-and-write-template-caches.md).
