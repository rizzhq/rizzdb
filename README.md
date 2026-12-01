# RizzDB

**An experimental single-node storage and transaction engine in Rust, built around one MVCC
core and per-table physical storage.**

> **Status: an experimental embedded library and PostgreSQL-wire server, not a production database.**
> RizzDB has a single-node storage and transaction engine: snapshot-isolated transactions, a
> write-ahead log with group commit, row-primary and column-primary LSM tables, ordered and
> bitmap/facet secondary indexes, a cost-based query engine with streaming operators and hash
> joins, a zero-dependency SQL frontend, crash recovery, online backup, an embedding facade crate
> (`rizzdb`), and a standalone PostgreSQL v3.0 wire server (`rizzdb-server`). Milestones P0–P3
> are closed (P3 on 2026-11-30), followed by Phases 31–35 from the [roadmap](docs/roadmap.md).
> There is no stable on-disk format and no stable API. Nothing here is claimed to be
> production-ready.
>
> **Which gate claims rest on.** GitHub Actions runs a short CI on every code push and the full
> matrix when started by hand, at least at every phase close. Hosted runs started on 2026-11-30;
> everything closed before that (P2 and the phases of P3) rested on local checks only
> ([decision log](docs/archive/p2-decision-log.md) rows 67, 81 and 135). Performance figures come from the GCP
> measurement host described in [docs/bench-gcp.md](docs/bench-gcp.md).

## Vision (direction, not built)

One database that can grow from an in-process library to a standalone server and later to a
distributed system without changing its logical data model or its semantics: transactional
access for application workloads, columnar scans for analytics, and secondary access paths for
facets and search, on one transactional foundation instead of several synchronized systems. The
working target is the database of an e-shop, transactional and analytical in one
([P2 plan](docs/archive/p2-plan.md#goal)). No claim of superiority over PostgreSQL, DuckDB or other
systems is made; comparisons are measured and reported in a
[standing comparison table](docs/experiments/comparison-table.md) (defined; no figures yet).

## Core thesis

**The transaction commits logical changes; physical storage materializes them.** As narrowed by
[ADR 0035](docs/adr/0035-resident-projections-retired.md):

- **One transactional core:** MVCC snapshots and one commit stream with a single commit order.
- **A table's storage is chosen at creation:** row-primary or column-primary. The table's
  storage is its own authority; a table is not stored twice. Converting a table's storage is not
  provided.
- **Secondary indexes:** ordered indexes are further trees of the table (authority,
  [ADR 0029](docs/adr/0029-ordered-secondary-indexes-as-table-trees.md)); bitmap/facet indexes
  are derived, rebuildable, and carry a coverage contract (invariants 5 and 7).

**Open question.** Whether one column-primary layout can serve transactional point access and
analytics on the same table, or whether a second representation (such as a covering index)
returns. In P2 the column-primary table met the analytics gate (criterion 4) while its warm point
read by key was accepted at 1.114 × against a 1.1 × gate
([P2 findings](docs/experiments/p2-findings.md#misses-carried-through-p2), row 43(b)); ADR 0035's
consequences leave the covering index open.

## Architecture as built

The workspace ([Cargo.toml](Cargo.toml)) has eleven crates under `crates/` plus the reference
model under `tests/model` and the test seeds under `tests/seed`. Phase 29 moves these
boundaries (in 29b `rizzdb-column` folded into `rizzdb-lsm` as `rizzdb_lsm::memtable`, and the
query AST moved from `rizzdb-core` to `rizzdb-query`; in 29c the engine's concurrency foundation
left `rizzdb-txn` as `rizzdb-base`, and indexes and facets left it as `rizzdb-index`;
[P3 plan](docs/archive/p3-plan.md)). Phase 35 adds the top-level `rizzdb` facade and server crate;
Phases 49–52 add `rizzdb-events` and `rizzdb-demo-shop`.

| Crate | What it holds |
| --- | --- |
| `rizzdb` | Public embedding facade (`Database`, `DatabaseConfig`, `StorageKind`, `Connection`, `PreparedStatement`, `QueryRows`, `RowRef`, `events`/`events_lazy`), zero-dependency PostgreSQL v3.0 wire protocol server (`server::Server`, `ServerHandle`), and the standalone `rizzdb-server` CLI binary |
| `rizzdb-core` | Identifiers (`RowId`, `Snapshot`, timestamps), schemas, data types (including `Decimal`, `Date`, `Timestamp`, `Json`, `Bytes`), values, encoded keys, batches, query results (`ResultSet`), errors |
| `rizzdb-log` | Durability: the `Vfs` I/O seam and the simulated file system `SimVfs`, the logical WAL, component files, the manifest, the checkpointer and recovery |
| `rizzdb-lsm` | The LSM tree: key encodings, run files (row and column formats), Bloom filters, block cache, levels, flushes and leveled compaction; the delta log (`memtable`), the chunked, append-only row-tree memtable of every LSM table (the key tree's memtable is the key log); the table-columns scan of an LSM table (`colscan`). It knows no transactions |
| `rizzdb-base` | The concurrency foundation below the engine and its indexes (ADR 0041): the loom switch (`sync`), lock classes, statistics, rank checks and the commit-section flag with the WAL-rollover state it resets (`locks`), the clock seam (`clock`), the published-root cell (`RootCell`) and the commit stream (`Subscription`, `Published`, `publish_to`). Only `rizzdb-txn` (and `rizzdb-index`) depend on it |
| `rizzdb-index` | Secondary indexes below the engine (ADR 0041; Phase 29c): the persistent structures of bitmap indexes, the path-copied B-tree map (`pmap`) and the chunked bitmap (`pbitmap`); the published roots and the representation contract (`rep`: `RepId`, `Root`, `RepControl`, `RepShared`); the synchronous framework (`sync_rep`: `SyncWriter`, `SyncReps` and the apply under `catch_unwind`, `SyncStats`) and the handover's catch-up and attach (`attach`); the bitmap index's root, value codes, shared state, writer with its prune install step, keep sets and row-source contract (`root`, `codes`, `shared`, `writer`, `keep`, `source`); the index file (`file`), the checkpoint decisions (`persist`) and the loading of persisted indexes at recovery (`recovery`); the facet request types and their set algebra (`facets`); the ordered-index key encoding, bookkeeping and deltas (`ordered`); gated checks and test support (`check`, `testing`). It names no engine type and does not depend on `rizzdb-lsm`; only `rizzdb-txn` depends on it |
| `rizzdb-txn` | The engine (`Engine`, `Session`, `Txn`): table storage traits, the commit pipeline, snapshot pins and GC, DDL, the engine glue of secondary indexes (the prune pass, the handover state machine, the transaction's index and facet reads, the online ordered-index build; ADR 0041 decision 4), checkpoints, backup |
| `rizzdb-query` | The query engine and SQL frontend: query AST and binder (`Query`, `Expr`, `BoundQuery`), typed logical plan IR (`LogicalPlan`) with 3-valued rewrites (`optimize`), cost-based physical access-path selection (`cost`, `Plan`), pull-based streaming operators (`FilterProjectOp`, `TopKOp`, `SortOp`), typed `MIN`/`MAX` and `SUM`/`COUNT` kernels, memory-bounded hash joins (`Inner`/`Left`/`Semi`/`Anti`, `execute_logical`), SQL lexer/parser/binder/executor (`sql`, CTEs, subqueries, `CASE`, scalar functions, `sqllogictest` corpus), facet queries, plan printing |
| `rizzdb-events` | Isolated `bitmapist`-style event & cohort analytics layered over `rizzdb-txn`: raw binary roaring-chunk `EventStore`, hot/cold LRU + O(1) `open_lazy`, `TimeBucket`, `EventExpr`, `CohortTable`, and zero-dependency HTTP/1.1 JSON server (`EventHttpServer`, `rizzdb-events-server`) |
| `rizzdb-demo-shop` | Self-contained Demo E-shop over embedded `rizzdb` + `rizzdb-events` with realistic deterministic seeder, faceted storefront, ACID checkout, SQL OLAP + cohort dashboard, SQL playground, live latency inspector, and scale-to-zero Cloud Run `Dockerfile` |
| `rizzdb-bench` | The experiment harness (`rizzdb-experiment`, `rizzdb-memory`): data generators, workloads, crash loops and measurements |
| `tests/model` (`rizzdb-model`) | The reference MVCC model the engine is checked against; it evaluates bound queries and re-exports the AST |
| `tests/seed` (`rizzdb-seed`) | Seeds for randomized tests (`RIZZDB_SEED`, ADR 0011), used by unit tests; the model re-exports it as `seed` |

**Commit pipeline** ([ADR 0023](docs/adr/0023-group-commit-and-watermarks.md), code in
`crates/rizzdb-txn/src/pipeline.rs`). A transaction prepares its record outside any lock. In the
commit section it is validated against the recent-change table (first-committer-wins), gets
`commit_ts = assigned_ts + 1`, and its record is appended to the WAL without a sync. The fsync
runs outside the section: the first waiting commit becomes the leader, syncs, and raises
`durable_ts`, so one fsync covers a group. Commits are then published strictly in `commit_ts`
order (apply to the tables the commit touched, then bitmap indexes, then the commit stream, then
`visible_ts`); snapshots read at `visible_ts`. `Durability::Sync` (the default) returns once the
commit is durable and visible; `Durability::Async` once it is visible. Each commit applies only
to the tables it touches ([ADR 0024](docs/adr/0024-narrow-table-storage-traits.md)).

**Maintenance today.** `EngineConfig::maintenance` is `Maintenance::Background { workers: 2 }`
by default (Phase 30b, [ADR 0042](docs/adr/0042-maintenance-driver.md)): the engine owns a
`WorkerPool` whose workers run its flush, compaction, checkpoint, WAL-spare, index and build
tasks; an idle task parks until it is woken, its timer passes or the fallback tick
(`maintenance_tick`, 100 ms). `Maintenance::Executor` runs the tasks on a caller's executor;
`Maintenance::Manual` runs nothing in the background (the embedder calls `Engine::maintain`,
`maintain_storage`, `gc` and `checkpoint`; stalled committers help, and WAL preallocation is
off). With a background executor version GC is a task too (`gc_interval`, 1 s). A failing
task's error is kept (`Engine::background_errors`), sent to `EngineConfig::events` and given
as a stalled write's `WriteStalled` cause; `Engine::close` returns it or the WAL seal's error,
and `Engine::settle` runs until no task has work.

**Table storage**, chosen when the table is created (`EngineConfig::row_storage`,
`column_primary_tables`):

- **Row-primary:** an LSM tree implemented in RizzDB with a row tree keyed by `RowId` and a key
  tree for the primary key ([ADR 0014](docs/adr/0014-lsm-row-store.md)).
- **Column-primary:** the same LSM, whose row-tree runs store row groups column-wise with typed
  encodings and zone maps; a scan merges only overlapping ranges
  ([ADR 0015](docs/adr/0015-column-primary-tables.md),
  [ADR 0034](docs/adr/0034-column-run-format-v2-and-no-merge-scan.md)).
- A **reference** authority (in-memory version maps) is kept as the test oracle.

**Secondary indexes:**

- **Ordered indexes** (1–16 columns, optionally unique) are more trees of their table: written in
  the same apply step as the rows, read at the same root, so they need no recheck
  ([ADR 0029](docs/adr/0029-ordered-secondary-indexes-as-table-trees.md)). Their build
  ([ADR 0030](docs/adr/0030-online-index-build-and-representation-drops.md)): `Building` from the
  `CreateIndex` record at `T0`, when every commit starts writing entries; a backfill scan writes
  the existing rows at `T0` into the tree's last level; a unique index is validated once; then
  `IndexReady` makes it `Ready`. Until then reads answer `NotCovered` and the planner uses the
  table. The build is an engine-side task (ADR 0030 amendments); without an executor it
  advances inside `maintain`.
- **Bitmap/facet indexes** (1–16 positions, optional numeric bands) are candidate supersets with
  a recheck, applied synchronously in the commit section, persisted as manifest components, and
  answer filtered facet counts ([ADR 0008](docs/adr/0008-bitmap-index-candidate-superset.md),
  [ADR 0031](docs/adr/0031-bitmap-dirty-only-on-change.md)–[0033](docs/adr/0033-multi-column-bitmap-indexes-and-bands.md)).
  A new one is built from a pinned snapshot, catches up from the commit stream, and becomes
  query-visible only when it attaches under the commit section
  ([ADR 0016](docs/adr/0016-synchronous-maintenance-and-non-blocking-reads.md)).
- `drop_index` removes either kind for every snapshot; the planner falls back to the table.

**Backup** ([ADR 0040](docs/adr/0040-online-backup.md)): `Engine::backup` holds the current
manifest, seals the WAL, copies every referenced file and the sealed WAL segments into an empty
directory, and writes the manifest last; opening the copy recovers exactly the commits up to the
backup's timestamp.

Every decision is an ADR: see the [ADR index](docs/adr/README.md) with each ADR's status.

### Non-negotiable invariants

1. **Snapshot equivalence.** Every supported access path must produce the same logical result for the same snapshot (except where an explicitly approximate query operator changes result quality, never visibility).
2. **Atomic commit publication.** A committed transaction becomes visible as a whole, not one mutated row or representation at a time.
3. **Durable recovery.** A reported successful durable commit survives the declared failure model and can be reconstructed from authoritative storage.
4. **Stable logical identity.** `RowId` does not depend on file offset, page address, or column-segment position.
5. **Explicit representation coverage.** A representation declares which partitions, columns, and snapshot interval it can answer, and how to reconcile missing changes.
   Since ADR 0035 the derived representations it governs are bitmap/facet indexes (`RepId::Index`
   in `crates/rizzdb-index/src/rep.rs`, re-exported as `rizzdb_txn::repr::RepId`), which answer `NotCovered` outside their coverage; a
   table's storage and its ordered-index trees are authority, covering from the table's lower
   bound up to `visible_ts` (ADR 0024, ADR 0029).
6. **Safe reclamation.** Compaction and version GC never discard data needed by an active supported snapshot, backup, replica, or index build.
7. **Deterministic index lifecycle.** Index builds and catch-up replay are idempotent, versioned, and only become query-visible after a valid publication boundary.

## Identity, MVCC and transactions

A row is identified by `RowId { sequence }`, allocated per table and never reused; it has no
partition ([ADR 0025](docs/adr/0025-encoded-keys-and-composite-primary-keys.md)). Primary keys
have 1–16 columns and are stored as order-preserving encoded `Key`s. A `Snapshot` is a `read_ts`
and the catalog version at it.

For an item `r` and snapshot `T`, the visible value is the latest committed version of `r` whose
commit timestamp is at most `T`, unless that version is a tombstone:

```text
read(r, T) = latest committed version of r with commit_ts <= T
```

Every storage and index honors this rule. Isolation is **snapshot isolation with
first-committer-wins** ([ADR 0005](docs/adr/0005-snapshot-isolation-first-committer-wins.md)):
write/write and key conflicts with commits after `read_ts` abort with `WriteConflict`, an
insert of a visible key fails with `DuplicateKey`, unique indexes add `UniqueViolation`, and
write skew is allowed (tested on the reference model). Read-write transactions
have an age limit and read-only snapshots a retention budget
([ADR 0017](docs/adr/0017-conflict-table-and-two-horizons.md)). Serializable isolation is not
implemented.

## Storage: authority and redundancy

Each table has one authoritative storage, recovered from its files and the WAL. A table's storage
is chosen at creation: row-primary, or column-primary since P1 Phase 15 (an LSM table whose
row-tree runs store column-format row groups, ADR 0015 and ADR 0034). A column layout is a
table's own authority, not a redundant copy: resident column projections of row-primary tables
were retired in P2 Phase 25b (ADR 0035), so a table that needs columnar scans is created
column-primary, and selective or ordered access comes from secondary indexes. Bitmap indexes are
derived and can be rebuilt; ordered indexes are part of the table.

Storage is selected through `EngineConfig`, not SQL. A SQL form is a sketch only, **not
implemented** and not claimed to be standard SQL:

```sql
CREATE TABLE events (
    id BIGINT PRIMARY KEY,
    tenant_id BIGINT NOT NULL,
    occurred_at TIMESTAMP NOT NULL,
    kind TEXT
) WITH (storage = 'column');

CREATE INDEX events_by_tenant_time ON events (tenant_id, occurred_at);
CREATE INDEX events_by_kind ON events USING BITMAP (kind);
```

## Correctness and testing

What runs (commands in [AGENTS.md](AGENTS.md); gates in the
[development process](docs/development-process.md#definition-of-done)):

- **The reference model** (`tests/model`): a naive single-threaded MVCC model whose semantics are
  normative; randomized histories are checked against it, seeds reproducible with `RIZZDB_SEED`.
- **Differentials:** the LSM and column-primary engines against the reference authority and each
  other, and every access path (row, column-primary, bitmap, ordered index) at the same snapshot.
- **Crash loops:** deterministic crash, recover and continue cycles on `SimVfs`, and crash
  campaigns in `rizzdb-bench`.
- **Loom** models of the commit pipeline and concurrent structures.
- The whole suite also runs with tiny LSM settings (`RIZZDB_LSM_TINY=1`) and with new tables
  column-primary (`RIZZDB_STORAGE=column`); both switches are read only by builds with the
  `testing` feature (tests, the bench's `verify` build), never by a production build.

## Not built: direction

- **Query engine and SQL.** What exists is `rizzdb-query`: a rule-based planner that picks a
  key point or range, a full or columnar table scan, an ordered-index path or a bitmap path (by a
  selectivity fraction, [ADR 0032](docs/adr/0032-filtered-facet-counts-and-bitmap-selection.md)),
  a scan-based executor with typed filter and aggregate kernels, and facet queries, through a builder API. A logical plan,
  streaming operators, hash join, a SQL frontend and cost-based planning are on the
  [roadmap](docs/roadmap.md).
- **Server:** a network server and protocol on top of owned sessions ([roadmap](docs/roadmap.md#4-embedding-facade-server--network-protocol)).
- **More index families:** JSON-path and full-text inverted indexes, vector (ANN) indexes,
  geospatial; none exists.
- **Extensions:** versioned, capability-checked extension functions, types and indexes; none
  exists.
- **Distributed:** replication seeded from an online backup and single-node partitions
  ([roadmap](docs/roadmap.md#7-scaling-partitions--replication)); sharding, replicated logs and object storage are
  unplanned direction.

## Prototype milestones

- [x] **M1 — Logical log and recovery:** stable row identity, commit records, atomic durable replay.
- [x] **M2 — MVCC transactions:** snapshots, write sets, conflict detection, version retention.
- [x] **M3 — Row representation:** basic point lookup, mutation, and ordered scans.
- [x] **M4 — Column representation:** done in P0 as projections (ADR 0007, superseded by ADR 0035); today column-primary tables.
- [x] **M5 — Index framework:** lifecycle, bitmap/facet index, snapshot verification.
- [x] **M6 — Query core:** vectorized batches, typed logical plan IR, streaming operators, memory-bounded hash joins, and cost-based access-path selection (follow-ups on the [roadmap](docs/roadmap.md)).
- [x] **M7 — SQL frontend and single-node server:** SQL parser/binder/executor (CRUD, DDL, CTEs, subqueries, `CASE`, functions), `sqllogictest` + SQLite/model differentials, `rizzdb` embedding facade, and PostgreSQL v3.0 TCP server (Extended Query/TLS on the [roadmap](docs/roadmap.md)).
- [ ] **M8 — Distributed prototype:** sharding, durable replication, fault injection, consistent reads ([roadmap](docs/roadmap.md)).

**Plans.**

- **P0** ([plan](docs/archive/prototype-plan.md), [review](docs/archive/p0-review.md)) and **P1**
  ([plan](docs/archive/p1-plan.md), [findings](docs/experiments/p1-findings.md),
  [review brief](docs/archive/p1-review-brief.md)) are closed.
- **P2** ([plan](docs/archive/p2-plan.md), [findings](docs/experiments/p2-findings.md),
  [review brief](docs/archive/p2-review-brief.md)) is closed: all seven exit criteria met in Phase 27,
  criterion 7 with a proxy and a restatement; the joint review was held on 2026-11-26
  ([decision log](docs/archive/p2-decision-log.md) rows 48–65).
- **P3**, consolidation with no new features ([plan](docs/archive/p3-plan.md)), is closed
  (2026-11-30, [close](docs/archive/p3-plan.md#milestone-close)). Phases 28 (process and tooling), 29a (deletion), 29b (crate boundaries), 29c
  (foundation and index crates), 30a (review defects) and 30b (a self-driving engine and the close
  measurement).
- **Roadmap** ([docs/roadmap.md](docs/roadmap.md)): prioritized living backlog (`#1`–`#24`) covering
  query engine, SQL, event/cohort analytics, demo e-shop, server, engine bounds, benchmarks, and
  partitions/replication.

## Open design questions

Answered by an ADR:

1. B+tree versus LSM for the first mutable authoritative representation: LSM ([ADR 0014](docs/adr/0014-lsm-row-store.md)).
2. Logical-only WAL versus logical commits plus physical logging: logical-only WAL ([ADR 0002](docs/adr/0002-logical-only-wal.md)), with component manifests ([ADR 0018](docs/adr/0018-wal-v2-manifest-v2-and-io.md), [ADR 0036](docs/adr/0036-manifest-edit-log.md)).
3. A safe commit-publication barrier: contiguous publication in commit order with three watermarks ([ADR 0003](docs/adr/0003-single-commit-sequencer.md), [ADR 0023](docs/adr/0023-group-commit-and-watermarks.md)).
4. Version IDs and schema epochs against column-segment construction: stable column identifiers and catalog versions ([ADR 0020](docs/adr/0020-stable-column-ids-and-schema-evolution.md)); column segments are retired ([ADR 0035](docs/adr/0035-resident-projections-retired.md)).
5. Per-representation coverage and delta reconciliation: coverage up to `visible_ts`, applied only for touched tables ([ADR 0024](docs/adr/0024-narrow-table-storage-traits.md)); no delta merge remains ([ADR 0035](docs/adr/0035-resident-projections-retired.md)).
6. Pinning, expiring and collecting old snapshots: two horizons and a pin policy ([ADR 0017](docs/adr/0017-conflict-table-and-two-horizons.md)).
7. The isolation level of the first release: snapshot isolation with first-committer-wins ([ADR 0005](docs/adr/0005-snapshot-isolation-first-committer-wins.md)). Predicate conflicts and serializable isolation remain open.

Open:

8. Which indexing contracts allow safe untrusted extensions?
9. Which parts of Arrow/DataFusion can be adopted without constraining the storage model? RizzDB has its own batch type for now ([ADR 0009](docs/adr/0009-own-batch-type-arrow-later.md)); Arrow is an open question on the [roadmap](docs/roadmap.md#active-backlog).
10. How can embedded transaction semantics carry forward to sharded distributed operation?
11. Can one column-primary layout serve point access and analytics on the same table (see [Core thesis](#core-thesis))?

## Project stage

RizzDB is experimental. An implementation exists as a Rust workspace; its APIs and on-disk formats
still evolve without migration (an older database is refused at open).

How work is done: [AGENTS.md](AGENTS.md), [docs/decision-log.md](docs/decision-log.md), and the
[development process](docs/development-process.md). The storage design before P1 is in
[RFC 0001](docs/rfcs/0001-storage-engine.md) (historical).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option.
