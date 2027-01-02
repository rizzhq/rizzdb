# RizzDB Architecture

## At a Glance

RizzDB is a **single-node transactional database written in safe Rust** (`#![deny(unsafe_code)]`,
with two audited exceptions in
[`crates/rizzdb-core/src/memory/alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs) and
[`crates/rizzdb-log/src/vfs/io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs)). It unifies
**OLTP**, **columnar analytics**, **faceted bitmaps**, and **BM25 full-text search** over one MVCC
engine — with zero duplicated OLTP/OLAP copies.

This page is the high-level architecture map. Deep subsystem truth lives in the living
specifications below, while [`docs/adr/`](../adr/README.md) records the foundational *why* behind
hard-to-reverse design choices.

```mermaid
flowchart LR
    client["Clients / ORMs\n(pgwire v3.0 or Rust API)"] --> front["Server & SQL Frontend\nrizzdb-server / rizzdb-query / rizzdb-sql\n(Auth, GucStack, Lexer, Binder -> SlotId IR)"]
    front --> exec["Query Engine\nrizzdb-exec / rizzdb-funcs\n(6-Stage Optimizer, Push Pipelines, Spill)"]
    exec --> txn["MVCC & Commit Pipeline\nrizzdb-txn / rizzdb-sync\n(Snapshot Isolation, FCW, RowLocks, Staged DDL)"]
    txn --> store["Authoritative LSM & Indexes\nrizzdb-store / rizzdb-lsm / rizzdb-index / rizzdb-seg\n(Row or Column .run, .blb, Derived .seg)"]
    store --> io["Storage, Memory & I/O\nrizzdb-log / rizzdb-wire / rizzdb-core\n(Logical WAL, MANIFEST, SharedMemoryLedger, Vfs/IoBatch)"]
```

### Subsystem Specifications

| Area | Living Specification | Primary Crates |
| --- | --- | --- |
| Storage, WAL, Manifest & Recovery | [Storage & WAL](storage-and-wal.md) | `rizzdb-wire`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-store` |
| MVCC, Commit Path, Locking & DDL | [MVCC & Transactions](mvcc-and-transactions.md) | `rizzdb-sync`, `rizzdb-txn` |
| Primary Keys, Ordered & Derived Indexes | [Indexes & Derived Segments](indexes-and-segments.md) | `rizzdb-index`, `rizzdb-seg` |
| Memory Budgets, Slabs, `FilePool` & `IoBatch` | [Memory & I/O](memory-and-io.md) | `rizzdb-core`, `rizzdb-log`, `rizzdb-lsm` |
| SQL Dialect, Types, Binder & Session | [SQL & Type System](sql-and-types.md) | `rizzdb-core`, `rizzdb-sql`, `rizzdb-funcs`, `rizzdb-query` |
| Relational Algebra, Optimizer & Vectorized Exec | [Query Execution](query-execution.md) | `rizzdb-exec`, `rizzdb-query` |
| `pgwire`, Auth, Runtime & Trust Boundaries | [Server & Security](server-and-security.md) | `rizzdb`, `rizzdb-server` |
| Crate DAG, `no_std`, Errors & Static Gates | [Crates, Errors & Static Gates](crates-and-errors.md) | Workspace-wide, [`tools/xtask`](../../tools/xtask) |
| Simulation, Oracles & Verification | [Testing & Verification](testing.md) | [`tests/`](../../tests/), [`crates/rizzdb-bench`](../../crates/rizzdb-bench), [`fuzz/`](../../fuzz/) |

---

## 1. Core Invariants

1. **Logical commits, single authoritative physical store:** Every table picks `row` or `column` LSM
   storage once at `CREATE TABLE`; data is never duplicated into separate OLTP/OLAP stores.
   Secondary indexes are derived structures maintained from the same commit stream.
2. **Strict snapshot equivalence:** Primary-key lookups, row/column scans, ordered/bitmap/JSON/FTS
   indexes, and virtual `pg_catalog` views all read the same MVCC snapshot, including uncommitted
   read-your-writes.
3. **By-construction bounded memory & evictable state:** Resident memory is governed by one additive
   `SharedMemoryLedger` spanning `MemoryManager` (`TrackedVec`/`TrackedBuf`/`AccountingVec`,
   `ConsumerGuard`, `CountingAlloc`-calibrated guards) and the dynamic physical-slab
   `MemoryArbitrator` (`WorkSlab`/`SizeClassSlabCache`). Caches evict under pressure, blocking query
   operators and large write sets spill to disk, and `rizzdb-server` exposes live drift
   (`rizzdb_memory_untracked_bytes`) plus per-query `QueryAllocScope` stats in `EXPLAIN ANALYZE`.
4. **Deterministic seams:** Storage I/O (`Vfs`), time (`Clock`), and scheduling (`Executor`) are
   injectable traits, so crash simulation, fault injection, and deterministic concurrency schedules
   run directly over production engine code.

*Design rationale:* [ADR-0011](../adr/0011-deterministic-io-and-simulation.md),
[ADR-0035](../adr/0035-resident-projections-retired.md),
[ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md),
[ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md),
[ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md).

---

## 2. Crate Layering

Production crates form an acyclic DAG enforced by `cargo xtask check-disallowed` (full boundary
rules and `#![no_std]` tiers in [Crates, Errors & Static Gates](crates-and-errors.md)):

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

The interactive showcase application lives under [`demo/shop`](../../demo/shop) and
[`demo/web`](../../demo/web) and connects to `rizzdb-server` strictly over `pgwire`.

*Design rationale:* [ADR-0041](../adr/0041-foundation-crate-and-index-crate.md),
[ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md),
[ADR-0117](../adr/0117-two-tier-no-std-crate-boundary-for-wire-kernels.md),
[ADR-0122](../adr/0122-sizeclassslabcache-and-unified-blockcache.md),
[ADR-0123](../adr/0123-closure-scoped-io-uring-iobatch-over-workslabs.md).

---

## 3. How the Subsystems Fit Together

### Data Model, MVCC & Commit Path
- **Type separation & schema evolution:** Logical SQL types map onto compact order-preserving
  physical types with stable `ColumnId`s so `ADD`/`DROP`/`RENAME COLUMN` never rewrites existing
  runs ([SQL & Type System](sql-and-types.md)).
- **Row identity:** Every row has a monotonic `RowId`. Optional primary keys use the same ordered
  unique index machinery as secondary indexes
  ([Indexes & Derived Segments](indexes-and-segments.md)).
- **Snapshot Isolation + FCW:** A single commit sequencer assigns monotonic commit timestamps,
  paired with group commit, three watermarks, `SnapshotRegistry` two horizons (`visibility` vs.
  `conflict`), `RowLockTable` (`FOR UPDATE/SHARE`, `WaitGraph`), unified spilled `WriteOverlay`, and
  atomic transactional DDL ([MVCC & Transactions](mvcc-and-transactions.md)).

*Design rationale:* [ADR-0003](../adr/0003-single-commit-sequencer.md),
[ADR-0005](../adr/0005-snapshot-isolation-first-committer-wins.md),
[ADR-0017](../adr/0017-conflict-table-and-two-horizons.md),
[ADR-0020](../adr/0020-stable-column-ids-and-schema-evolution.md),
[ADR-0023](../adr/0023-group-commit-and-watermarks.md),
[ADR-0060](../adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md),
[ADR-0081](../adr/0081-large-transactions-are-wal-chunks-with-a-commit.md),
[ADR-0082](../adr/0082-row-locks-in-a-lock-table-of-the-transaction.md).

### Storage, Derived Indexes & Crash Recovery
- **Authoritative LSM storage (`rizzdb-lsm`, `rizzdb-store`):** Tables write to a delta memtable and
  flush immutable `.run` files (row or compressed columnar with zone maps and shredded JSON
  subcolumns). Large non-key values live in chunked CRC-32C `.blb` blobs
  ([Storage & WAL](storage-and-wal.md)).
- **Derived indexes (`rizzdb-index`, `rizzdb-seg`):** Ordered secondary indexes (column, partial,
  expression) share LSM `.run` machinery; bitmap/facet, JSON path bitmap, and BM25 FTS indexes use
  manifest-registered `.seg` segments with bounded signed deltas and exact MVCC rechecks
  ([Indexes & Derived Segments](indexes-and-segments.md)).
- **On-disk files, recovery & verification:** `LOCK`, `MANIFEST-*` (edit log), `wal-*.log` (logical
  WAL), `*.run`, `*.seg`, and `*.blb` all carry `RZ*` magic headers and CRC-32C framing, supporting
  fast crash recovery, online `BACKUP TO`, online `VERIFY DATABASE`, offline CoW
  `rizzdb-server verify`, and background scrubbing ([Storage & WAL](storage-and-wal.md)).

*Design rationale:* [ADR-0002](../adr/0002-logical-only-wal.md),
[ADR-0014](../adr/0014-lsm-row-store.md), [ADR-0015](../adr/0015-column-primary-tables.md),
[ADR-0036](../adr/0036-manifest-edit-log.md),
[ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md),
[ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md),
[ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md).

### Query Pipeline, Execution & Server Runtime
1. **Parse & bind (`rizzdb-sql`):** Bounded iterative parser and unified `SqlBinder`/`TypeCoercer`
   produce a typed `SlotId` IR with explicit `Param` nodes ([SQL & Type System](sql-and-types.md)).
2. **Plan, optimize & execute (`rizzdb-exec`):** One logical relational algebra, 6-stage optimizer,
   execution-time cost-based access-path selection, engine-scoped plan caches, push pipelines over
   columnar `Batch`es, explicit `QueryCtx` budgets/cancellation, and CRC-framed spilling operators
   ([Query Execution](query-execution.md)).
3. **Server & security (`rizzdb-server`):** Event-driven `pgwire` v3.0 server with atomic framing,
   resumable portals, `SCRAM-SHA-256-PLUS`, TLS, read-only user perimeter, pre-auth `CancelRequest`
   isolation, and two-phase `SIGTERM` drain ([Server & Security](server-and-security.md)).

*Design rationale:* [ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md),
[ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md),
[ADR-0078](../adr/0078-physical-execution-is-push-pipelines-of-sources.md),
[ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md),
[ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md),
[ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md),
[ADR-0110](../adr/0110-event-driven-server-runtime-pre-auth.md).
