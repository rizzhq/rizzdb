# NexDB

**An experimental, storage-first SQL database built around universal MVCC and multiple first-class physical representations.**

> **Status: design / pre-prototype.** NexDB is an architectural exploration, not a working database. The interfaces, SQL syntax, implementation choices, and roadmap below are proposals rather than supported functionality. There are no published performance or correctness guarantees.

## Vision

Build one SQL database that can evolve from an in-process library, to a standalone server, to a distributed cloud system without changing its logical data model or SQL semantics.

NexDB aims to combine:

- Transactional row-oriented access for application workloads.
- Compressed column-oriented access for analytical scans.
- Secondary access paths for facets, JSON, full-text, and vector search.
- Extensibility through versioned, capability-aware extensions.
- Standards-oriented SQL with pragmatic PostgreSQL dialect and wire-protocol compatibility.
- A deployment architecture that supports local storage, replicated logs, sharding, and decoupled compute/storage.

The goal is not to claim superiority to PostgreSQL, DuckDB, ClickHouse, or specialized search systems. It is to explore whether a single transactional foundation and optimizer can offer competitive performance across selected workloads while eliminating cross-database synchronization.

## Core thesis

**The transaction commits logical changes; physical representations materialize those changes.**

A table is a logical collection of rows with stable identities and versioned values. Its row pages, column segments, posting lists, and vector indexes are alternative physical representations with explicit snapshot-coverage contracts. They do not define SQL visibility independently.

NexDB separates five concerns:

1. **Logical data model:** tables, schemas, stable row identities, and data types.
2. **Transactional core:** snapshots, write intents, conflict detection, commit ordering, and recovery.
3. **Representation engine:** row, column, and index layouts with different update and scan strategies.
4. **Query engine:** SQL binding, optimization, and vectorized execution across representations.
5. **Runtime:** embedded, server, and eventually distributed storage/compute arrangements.

## Proposed architecture

```text
   Embedded API / SQL / PostgreSQL wire protocol
                         |
              Parser / Binder / Catalog
                         |
             Cost-Based SQL Optimizer
                         |
             Vectorized Execution Engine
                         |
            Transaction / Snapshot Core
                (Universal MVCC)
                         |
               Representation Catalog
                         |
       +-----------------+--------------------+
       |                 |                    |
    Row pages       Column segments     Secondary indexes
    + deltas        + delta merge        B-tree / bitmap /
                                         inverted / vector
       +-----------------+--------------------+
                         |
         Logical commit log / WAL / manifests
                         |
             Storage and runtime adapters
              /                      \
        Local files           Replicated log +
                              object storage
```

### Non-negotiable invariants

1. **Snapshot equivalence.** Every supported access path must produce the same logical result for the same snapshot (except where an explicitly approximate query operator changes result quality, never visibility).
2. **Atomic commit publication.** A committed transaction becomes visible as a whole, not one mutated row or representation at a time.
3. **Durable recovery.** A reported successful durable commit survives the declared failure model and can be reconstructed from authoritative storage.
4. **Stable logical identity.** `RowId` does not depend on file offset, page address, or column-segment position.
5. **Explicit representation coverage.** A representation declares which partitions, columns, and snapshot interval it can answer, and how to reconcile missing changes.
6. **Safe reclamation.** Compaction and version GC never discard data needed by an active supported snapshot, backup, replica, or index build.
7. **Deterministic index lifecycle.** Index builds and catch-up replay are idempotent, versioned, and only become query-visible after a valid publication boundary.

## Logical identity and MVCC

A minimal conceptual model:

```rust
struct RowId {
    partition_id: u32,
    sequence: u64,
}

struct Snapshot {
    read_ts: u64,
    catalog_version: u64,
}

struct RowMutation {
    table_id: TableId,
    row_id: RowId,
    operation: MutationKind,
    changes: ColumnChanges,
}
```

These are illustrative types, **not** a finalized wire or on-disk format. Transaction IDs, commit timestamps, schema versions, and representation-local identifiers must remain separate concepts. In distributed mode, partition ownership and routing generations also need explicit identities.

For an item `r` and snapshot `T`, the visible value is the latest committed version of `r` whose commit timestamp is at most `T`, unless that version is a tombstone:

```text
read(r, T) = latest committed version of r with commit_ts <= T
```

Physical storage may use version chains, timestamp-suffixed keys, immutable segments with deltas, or another layout. They must all honor the same logical visibility rule.

### Transaction lifecycle (single-node target)

1. Start a transaction against a consistent snapshot; accumulate private writes.
2. Validate write/write conflicts, constraints, and the guarantees required by the isolation level.
3. Assign a commit order and produce an authoritative logical mutation record.
4. Atomically persist the commit record and commit marker according to durability policy.
5. Publish the complete commit to authoritative reads only after the durable decision and required in-memory publication steps.
6. Apply secondary representations synchronously or asynchronously, subject to their snapshot contracts.

A logical change stream is distinct from physical page logging, checkpoint data, and structural maintenance records. The recovery design must define their ordering and replay rules.

Initial target: **snapshot isolation**, with read committed as a possible additional mode. Serializable isolation requires extra conflict/predicate validation and is a later milestone; snapshot isolation alone permits write skew.

## First-class physical representations

`DataRepresentation` is a conceptual interface, not a requirement that every format be implemented with the same low-level KV operations.

```rust
trait DataRepresentation {
    fn capabilities(&self) -> Capabilities;

    fn scan(
        &self,
        snapshot: Snapshot,
        columns: &[ColumnId],
        predicate: &Predicate,
    ) -> BatchStream;

    fn fetch(
        &self,
        snapshot: Snapshot,
        row_ids: &[RowId],
        columns: &[ColumnId],
    ) -> RecordBatch;

    fn apply_changes(
        &mut self,
        changes: &CommittedChangeBatch,
    ) -> Result<ApplyProgress>;
}
```

Production interfaces will need asynchronous I/O, resource ownership, cancellation, error types, capability negotiation, and explicit snapshot-coverage checks.

### Row representation

Optimized for point reads, index lookups, and updates. Candidate implementations include B+tree pages or an LSM-based layout. The first prototype should choose one rather than implement both.

### Column representation

Immutable compressed column segments optimized for batch scans, predicates, joins, and aggregation. Mutable and recently committed data is handled through a versioned delta layer; background compaction consolidates segments and deltas without changing logical visibility.

Possible encodings include dictionary, run-length, delta, and bit-packing; zone maps and statistics support data skipping.

### Snapshot-aware column reads

```text
Column segment at T0
        +
Committed changes in (T0, T]
        +
Transaction-local writes (when relevant)
        =
Logical snapshot at T
```

Updates and deletes must invalidate older row versions correctly. An immutable segment's watermark is not permission to serve stale answers for newer snapshots.

A representation's `complete_through` watermark must represent a **contiguous applied prefix** of the relevant commit stream, not merely the highest observed timestamp.

### Authority and redundancy

Row and column formats should be first-class **query access paths**, but a partition needs an unambiguous authoritative recovery path. Initially this can be a durable commit stream plus an authoritative checkpoint/state representation. Secondary representations (indexes) can lag and be rebuilt. A table's storage is chosen at creation: row-primary, or column-primary since P1 Phase 15 (an LSM table whose row-tree runs store column-format row groups, ADR 0015 and ADR 0034). A column layout is a table's own authority, not a redundant copy: resident column projections of row-primary tables were retired in P2 Phase 25b (ADR 0035), so a table that needs columnar scans is created column-primary, and selective or ordered access comes from secondary indexes.

Proposed, non-standard SQL sketch:

```sql
CREATE TABLE events (
    id BIGINT PRIMARY KEY,
    tenant_id BIGINT NOT NULL,
    occurred_at TIMESTAMP NOT NULL,
    kind TEXT,
    payload JSON
) WITH (storage = 'column');

CREATE INDEX events_by_tenant_time ON events (tenant_id, occurred_at);
CREATE INDEX events_by_kind ON events USING BITMAP (kind);
```

This syntax illustrates intent; it is not implemented and is not claimed to be standard SQL.

## Unified index framework

Indexes are materialized access paths over logical rows, governed by the same visibility and publication rules as other representations.

Candidate index families:

- B-tree / ordered indexes for selective lookups and range scans.
- Bitmap or roaring-bitmap-style indexes for facets and set operations.
- Inverted indexes for JSON paths and full-text search.
- Vector indexes (e.g., HNSW) for approximate nearest-neighbor search.
- Later: geospatial and custom extension-provided indexes.

Each candidate access path should expose:

| Capability | Meaning |
| --- | --- |
| Exactness | Exact match vs. approximate query semantics |
| Ordering | Guaranteed result order, if any |
| Coverage | Partitions, columns, and supported snapshot interval |
| Covering fetch | Whether it can produce projected values without base fetch |
| Predicate support | Pushdown and post-filter requirements |
| Cost | Estimated CPU, I/O, memory, and network overhead |
| ANN quality | Recall target/estimate and reranking requirements |

An index build follows a state machine such as `REGISTERED -> BUILDING -> CATCHING_UP -> READY`. The builder chooses a snapshot, backfills it, applies a continuous stream of subsequent commits, then publishes the index atomically only when coverage is proven.

Approximate vector search introduces recall considerations; visibility correctness must never be approximate. Filtered ANN searches may require pre-filtering, post-filtering with oversampling, or an exact fallback.

Illustrative future syntax:

```sql
CREATE INDEX products_facets ON products USING FACET (brand, category);
CREATE INDEX products_json ON products USING INVERTED (attributes);
CREATE INDEX products_embedding ON products USING HNSW (embedding);
```

## Query engine

One logical SQL semantics layer serves all deployments:

```text
SQL dialect -> AST -> binder/type checking -> logical IR
-> memo-based cost optimizer -> physical plan -> vectorized operators
```

The optimizer chooses row fetch, column scan, bitmap intersection, inverted lookup, ANN search, or hybrid plans according to cardinality, snapshot coverage, delta-merge cost, selectivity, data locality, and resource constraints.

Apache Arrow may be useful for batch interchange, but does not have to dictate all internal memory layouts. Apache DataFusion is worth evaluating for an initial query prototype; deep storage-aware optimization may require custom components.

**SQL compatibility goals:** standards-oriented SQL, SQL/JSON, and pragmatic PostgreSQL syntax compatibility. PostgreSQL dialect, wire-protocol, and full behavioral compatibility are different goals. No claim of full PostgreSQL compatibility is made.

## Extensions

A versioned extension system should eventually support scalar/aggregate functions, types, indexes, table functions, and external data providers. WASM is a candidate for portable isolated functions; native extensions can serve performance-critical components with stricter trust and ABI requirements.

Persistent extensions need capability and version checks, deterministic recovery behavior, lifecycle handling, and distributed deployment policies.

## Deployment roadmap

### 1. Embedded

- In-process runtime, `:memory:` and local database files.
- Local snapshots, WAL, page/segment cache, and transaction management.
- Deterministic recovery and a minimal public API.

### 2. Single-node server

- Same transaction and representation semantics.
- SQL network server, optional PostgreSQL wire protocol, authentication, observability, backup/restore.
- Replication and operational hardening before production claims.

### 3. Distributed / cloud

- Partition/shard ownership with fencing epochs.
- Replicated durable commit logs for low-latency writes.
- Immutable snapshots and segments in object storage.
- Independent elastic read compute with local SSD caching.
- Distributed read plans and consistent snapshot metadata.
- Shard-local transactions first; multi-shard atomic commits and serializable transactions later.

**Object storage is not assumed to be the synchronous commit path for each OLTP write.** The durable log and shard ownership protocol must define durability and failover. Multi-shard transactions require a recoverable commit protocol (for example, 2PC over replicated participant logs), consistent timestamps, and coordinator-failure handling.

## Correctness and testing strategy

The first prototype is a **storage correctness experiment**, not a benchmark contest.

- Build a simple reference in-memory MVCC model.
- Differentially compare row scans, column scans, index scans, and hybrid scans at identical snapshots.
- Property-test insert/update/delete histories and schema evolution boundaries.
- Inject crashes before/after log flush, commit publication, checkpoint, and compaction.
- Validate read-your-writes, atomic publication, conflict behavior, and snapshot retention.
- Test index backfill/replay idempotency and interrupted rebuilds.
- Measure and bound write amplification, read amplification, snapshot pinning, and compaction backlog.

Once correctness holds, compare selected workloads against PostgreSQL, DuckDB, ClickHouse, and specialized index/search engines. Track point-read/update p95/p99, bulk ingest, analytical scans, filtered top-k recall/latency, memory usage, and mixed-workload interference. Avoid broad performance claims without reproducible benchmark setups.

## Prototype milestones

- [x] **M1 — Logical log and recovery:** stable row identity, commit records, atomic durable replay.
- [x] **M2 — MVCC transactions:** snapshots, write sets, conflict detection, version retention.
- [x] **M3 — Row representation:** basic point lookup, mutation, and ordered scans.
- [x] **M4 — Column representation:** immutable segments, delta merge, snapshot-correct scans.
- [x] **M5 — Index framework:** lifecycle, bitmap/facet index, snapshot verification.
- [ ] **M6 — Query core:** vectorized batches, filtering, aggregates, early cost-based planning. (P0 slice done: typed kernels, filtering, aggregates, rule-based planning; cost-based planning open)
- [ ] **M7 — SQL frontend and single-node server:** minimal usable SQL subset, network protocol.
- [ ] **M8 — Distributed prototype:** sharding, durable replication, fault injection, consistent reads.

**Plans.** P0 ([plan](docs/prototype-plan.md), [review brief](docs/p0-review.md)) and P1
([plan](docs/p1-plan.md), [findings](docs/experiments/p1-findings.md), [review brief](docs/p1-review-brief.md))
are closed. **P2 is complete** ([plan](docs/p2-plan.md)): measured in Phase 27 on the
decision-grade host, all seven exit criteria are met, criterion 7 with a proxy and a restatement accepted at the joint review ([findings](docs/experiments/p2-findings.md)); it awaits the joint review
([brief](docs/p2-review-brief.md)). P2 advanced M6 (typed vectorized scans and a
selectivity-based choice between index and column scan; cost-based planning still open).
**P3** is a consolidation milestone with no new features ([plan](docs/p3-plan.md), Draft):
process and tooling, deletion and crate boundaries, an engine that maintains itself. **P4**
(query engine, SQL, server; M6–M7) is drafted ([plan](docs/p4-plan.md), Draft); replication and
partitions (part of M8) move to P5.

### First end-to-end experiment

Use a table with at least one million generated records, with `id`, `category`, `value`, and JSON payload columns. Maintain the table in row-primary and in column-primary storage, each with a category bitmap index (P0 ran it with a column projection of the row table; projections were retired in Phase 25b, ADR 0035). Concurrently perform randomized updates, historical snapshot reads, aggregates, faceted filters, and background compaction. Check every result against the reference model at the same snapshot; then test crash/recovery and measure overhead.

## Proposed Rust workspace

```text
nexdb/
├── crates/
│   ├── nexdb-core/          # Logical IDs, schemas, common types
│   ├── nexdb-txn/           # MVCC, conflict detection, snapshots
│   ├── nexdb-log/           # Durability, WAL, recovery, checkpoints
│   ├── nexdb-storage/       # Representation contracts and I/O
│   ├── nexdb-row/           # Row format
│   ├── nexdb-column/        # Delta log: the memtable of LSM tables
│   ├── nexdb-index/         # Index interfaces and lifecycle
│   ├── nexdb-query/         # Logical/physical execution
│   ├── nexdb-sql/           # Parsing, binding, SQL semantics
│   ├── nexdb-embedded/      # In-process runtime
│   ├── nexdb-server/        # Standalone server
│   └── nexdb-distributed/   # Future distributed runtime
├── tests/
│   ├── model/
│   ├── recovery/
│   └── differential/
└── docs/
    └── rfcs/
```

The directory tree is a proposed target, not an existing implementation. The initial repository can start much smaller.

## Open design questions

1. B+tree versus LSM for the first mutable authoritative representation?
2. Logical-only WAL versus a combination of logical commits and physical page/manifest logging?
3. What constitutes a safe commit-publication barrier after recovery and during concurrent reads?
4. How should version IDs and schema epochs interact with column-segment construction?
5. What are the exact semantics of per-representation coverage and delta reconciliation?
6. How should old snapshots be pinned, expired, and garbage-collected?
7. Which isolation level is required for the first release, and how are predicate conflicts handled later?
8. Which indexing contracts allow safe untrusted extensions?
9. Which parts of Arrow/DataFusion can be adopted without constraining the storage model?
10. How can embedded transaction semantics carry forward to sharded distributed operation?

## Project stage

NexDB is currently private, experimental design work. There are no install instructions because no implementation has been published. APIs and formats will change. A license and contribution policy have not yet been chosen.

The next step is to turn the core invariants into a focused storage-engine RFC covering version encoding, WAL/checkpoint formats, `read(snapshot)`, `commit()`, `compact()`, and crash-recovery state machines before expanding the implementation scope.