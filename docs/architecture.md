# RizzDB Architecture

RizzDB is one database for OLTP, analytics, and search — PostgreSQL wire-compatible and written in
safe Rust. It unifies transactional workloads, per-table row or column storage, faceted bitmap
filtering, BM25 full-text search, and semi-structured JSON inside one MVCC engine without dual-copy
pipelines or CDC lag.

For product positioning see [Positioning & Competitive Landscape](positioning.md); for SQL dialect
boundaries see [PostgreSQL Compatibility & SQL Matrix](postgresql-compatibility.md); for individual
design rationales see the [Architecture Decision Records (ADRs)](adr/README.md).

## 1. Core Thesis & Invariants

1. **Transactions commit logical changes; physical storage materializes them ([ADR-0035](adr/0035-resident-projections-retired.md)).**
   Every table chooses one authoritative physical layout (`row` or `column` LSM) at `CREATE TABLE`.
   Data is never duplicated into separate OLTP and OLAP stores. Secondary indexes (ordered, bitmap,
   full-text, and JSON path bitmap) are derived structures maintained against the same commit stream.
2. **Strict snapshot equivalence.** Every access path — primary-key lookups, full or columnar scans,
   ordered indexes, bitmap facet counts, full-text BM25 ranking, JSON path lookups, and virtual
   `pg_catalog` views — observes the exact same MVCC snapshot, including a transaction's own
   uncommitted writes.
3. **Memory safety.** The workspace enforces `#![deny(unsafe_code)]`, with `unsafe` confined solely
   to the benchmark peak-memory counter in `rizzdb-bench` ([ADR-0028](adr/0028-counting-allocator-for-rizzdb-memory.md),
   verified by `cargo xtask check-disallowed`).
4. **Deterministic seams ([ADR-0011](adr/0011-deterministic-io-and-simulation.md)).**
   Storage I/O, wall/monotonic time, and background concurrency flow through injectable traits
   (`Vfs`, `Clock`, `Executor`), allowing crash simulation, fault injection, and deterministic
   concurrency testing over production engine code.

## 2. Workspace & Crate Layering

Production crates form a strict acyclic hierarchy enforced by `cargo xtask check-disallowed`
([ADR-0041](adr/0041-foundation-crate-and-index-crate.md),
[ADR-0050](adr/0050-minimal-runtime-dependency-surface-and-optional.md)):

```mermaid
flowchart TB
    subgraph Entry["Public Entry Points"]
        server["rizzdb-server — pgwire, SCRAM, TLS, /metrics"]
        facade["rizzdb — embedded Rust facade"]
    end

    query["rizzdb-query — SQL entry points, facets, query control, pg_catalog"]

    subgraph CoreEngine["SQL Frontend & MVCC Engine"]
        sql["rizzdb-sql — lexer, parser, binder, typed IR"]
        txn["rizzdb-txn — Engine, Txn, DDL, maintenance, backup, bulk load"]
    end

    subgraph Subsystems["Storage, Concurrency & Indexes"]
        store["rizzdb-store — LSM authority, narrow TableReader, blob catalog"]
        lsm["rizzdb-lsm — row & column runs, encodings, compaction"]
        sync["rizzdb-sync — sync/loom, lock ranks, Clock, root cells"]
        index["rizzdb-index — ordered, bitmap, FTS, JSON bitmap"]
    end

    log["rizzdb-log — Vfs, SimVfs, WAL, Manifest, Checkpointer"]
    core["rizzdb-core — IDs, types, values, schema, keys, Batch, JSON"]

    server --> facade
    server --> query
    facade --> query
    query --> sql
    query --> txn
    sql --> core
    txn --> store
    txn --> lsm
    txn --> sync
    txn --> index
    txn --> log
    store --> lsm
    store --> sync
    store --> log
    index --> sync
    index --> log
    lsm --> log
    sync --> log
    log --> core
```

| Crate / Area | Responsibility | Boundary Rules |
| --- | --- | --- |
| [`crates/rizzdb-core`](../crates/rizzdb-core) | Identifiers (`TableId`, `ColumnId`, `RowId`, `Timestamp`, `TxnId`), data types, values, schemas, key encoding, columnar `Batch`/`ResultBatch`, JSON helpers, errors, the `Resources` trait storage polls for cancellation and memory, and the unified `MemoryManager` ([ADR-0088](adr/0088-unified-memorymanager-for-engine-query-txn-spill.md)). | Zero internal crate dependencies. |
| [`crates/rizzdb-log`](../crates/rizzdb-log) | `Vfs` / `StdVfs` / `SimVfs`, CRC-32C checksums, logical WAL writer/reader, manifest edit log, `Checkpointer`, file-id leases, crash recovery primitives. | Depends only on `rizzdb-core`. |
| [`crates/rizzdb-sync`](../crates/rizzdb-sync) | Concurrency foundation: `loom`/`shuttle` sync switch, lock classes/ranks/stats, `Clock` seam, published-root cell, commit stream. | Depended on only by `rizzdb-store`, `rizzdb-txn`, and `rizzdb-index`. |
| [`crates/rizzdb-lsm`](../crates/rizzdb-lsm) | Immutable run-file formats (row, key, ordered-index, columnar), typed column encodings, LZ4/FSST compression, Bloom filters, `BlockCache`, bounded `RunFiles` cache, delta memtable, `KeyLog`, flush and leveled compaction logic. | Stateless with respect to transactions and locks; depends on `rizzdb-core`, `rizzdb-log`. |
| [`crates/rizzdb-store`](../crates/rizzdb-store) | Table storage authorities (`LsmAuthority`, `LsmEnv`, `BlobCatalog`, `CheckedVfs`, `StorageCounters`, `LsmStats`), narrowed 11-method `TableReader` and write/GC/durability traits ([ADR-0024](adr/0024-narrow-table-storage-traits.md), [ADR-0091](adr/0091-move-lsm-authority-into-rizzdb-store-and-make.md)), and the test-only in-memory `RefAuthority` oracle (`feature = "testing"`). | Sits directly below `rizzdb-txn`; depends on `rizzdb-sync`, `rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`. |
| [`crates/rizzdb-index`](../crates/rizzdb-index) | Secondary index data structures: persistent roaring-bitmap maps (`pmap`/`pbitmap`), facet set algebra, ordered-index key encoding, and manifest-registered `.seg` segment formats, bounded signed deltas, merges, and block-cached evaluators for bitmap/facet, dynamic JSON path bitmap, and 64-bit full-text indexes ([ADR-0083](adr/0083-derived-indexes-are-manifest-registered-segments.md)). | No dependency on `rizzdb-lsm` or engine types; depended on only by `rizzdb-txn`. |
| [`crates/rizzdb-txn`](../crates/rizzdb-txn) | Transactional engine (`Engine`, `Session`, `Txn`, `ReadTxn`), MVCC `SnapshotRegistry`, `ConflictTable`, group-commit pipeline, transactional DDL staging, thin `Table` / `LsmStorage` facade, background maintenance & `Executor`, online backup, direct-run bulk load, and manifest-registered segment stores for bitmap, JSON path, and full-text indexes. | Owns publication, locks, pins, and horizons across storage and index crates. |
| [`crates/rizzdb-sql`](../crates/rizzdb-sql) | Pure SQL frontend: lexer, parser (bounded by the `Limit` table, [ADR-0066](adr/0066-frontend-query-limits-table-and-iterative.md)), `CatalogLookup` seam, metadata describer, unified `SqlBinder` + `TypeCoercer` ([ADR-0062](adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md)), `BindScope` ([ADR-0068](adr/0068-one-from-clause-namespace-in-bindscope.md)), `AggregatePlan` ([ADR-0069](adr/0069-one-bound-aggregate-plan-for-grouped-selects.md)), row binder (`DEFAULT`/`CHECK`/`SET`/`RETURNING`/`ON CONFLICT`), and `Parsed::utility()` for DDL/maintenance. Binds once to concrete final types with `Param` nodes ([ADR-0079](adr/0079-one-logical-plan-algebra-staged-optimizer-and.md)); the AST stays private to this crate. | Depends solely on `rizzdb-core`. |
| [`crates/rizzdb-exec`](../crates/rizzdb-exec) | Unified query planner and vectorized executor ([ADR-0079](adr/0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0080](adr/0080-explicit-query-context-one-memory-reservation.md)): scalar functions, linear-time regex, cost-based access-path selection (PK/ordered/bitmap/JSON-bitmap/FTS pushdowns), joins (`INNER`/`LEFT`/`RIGHT`/`FULL`/semi/anti + Grace hash-join spill), aggregates (`FILTER`, ordered-set `array_agg`/`string_agg`), window functions ([ADR-0094](adr/0094-sql-window-functions-and-aggregate-filter.md)), set ops (`UNION`/`INTERSECT`/`EXCEPT`), `WITH RECURSIVE` ([ADR-0093](adr/0093-persisted-sql-views-set-operations-and-recursive.md)), correlated subqueries, SRFs (`unnest`/`generate_subscripts`/`generate_series`, [ADR-0095](adr/0095-native-sql-arrays-ordered-set-aggregates-and-set.md)), DML writes (`INSERT`/`UPDATE`/`DELETE`/`ON CONFLICT`/`RETURNING`/FKs), plan cache, and `EXPLAIN [ANALYZE]` ([ADR-0086](adr/0086-explain-text-of-the-new-engine-s-plans.md)). | Depends on `rizzdb-core`, `rizzdb-sql`, and `rizzdb-txn`. |
| [`crates/rizzdb-query`](../crates/rizzdb-query) | SQL entry points (`execute_sql*`, `prepare_sql`, `PreparedSql`; [ADR-0087](adr/0087-sql-is-the-one-query-entry-the-builder-query.md)), DDL and transaction control (tables, views, schemas, sequences), facet API, `QueryMemoryPool` and query control, bulk-load/`COPY` row validation, and virtual `pg_catalog` / `information_schema` sources. | Bridges `rizzdb-sql`, `rizzdb-exec`, and `rizzdb-txn`. |
| [`crates/rizzdb`](../crates/rizzdb) | Public embedded Rust facade (`Database`, `Connection`, `PreparedStatement`, `bulk_load`, `verify`, metrics). | Minimal runtime dependencies; zero TLS/HTTP/experimental deps. |
| [`crates/rizzdb-server`](../crates/rizzdb-server) | Standalone PostgreSQL v3.0 wire-protocol server (`Simple` & `Extended` query, `COPY FROM STDIN` / `COPY TO STDOUT`, `SCRAM-SHA-256`, optional `rustls` TLS, connection/timeout/memory caps, `/metrics`, `verify` CLI). | Production server binary built over `rizzdb`. |
| [`crates/rizzdb-demo-shop`](../crates/rizzdb-demo-shop), [`crates/rizzdb-bench`](../crates/rizzdb-bench) | 1M-product demo e-shop (with [`web/`](../web/) Preact frontend) and benchmark/memory harness. | Non-core applications. |
| [`experimental/rizzdb-events`](../experimental/rizzdb-events), [`otel`](../experimental/rizzdb-otel), [`http`](../experimental/rizzdb-http) | Exploratory roaring-bitmap cohort events, OTel observability backend, and minimal HTTP/1.1 server. | Excluded from production builds; core crates never depend on [`experimental/`](../experimental/). |
| [`tests/model`](../tests/model), [`tests/seed`](../tests/seed), [`fuzz/`](../fuzz/), [`tools/xtask`](../tools/xtask) | MVCC reference model, shared seed helpers, `cargo-fuzz` targets, and Rust-based workspace lints (`check-disallowed`, `count-lines`). | Verification and tooling. |

## 3. Data Model & Type System

`rizzdb-core` separates logical SQL types from their physical storage representation so storage
codecs, comparison kernels, and index encoders dispatch on a compact set of physical types whose
order matches logical order ([ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md),
[ADR-0095](adr/0095-native-sql-arrays-ordered-set-aggregates-and-set.md),
[ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md)):

- **Logical types:** `Int16`, `Int32`, `Int64`, `Float32`, `Float64` (canonicalized NaN/signed
  zero), `Bool`, `Text` (UTF-8), `Json` (normalized), `Decimal { precision: 1..=38, scale }`,
  `Date` (Gregorian day), `Timestamp` (microseconds without time zone), `TimestampTz`
  (timezone-aware UTC microseconds), `Uuid` (16-byte RFC 4122,
  [ADR-0098](adr/0098-native-uuid-values-3-tier-sql-coercion-and.md)), `Bytes`, and 1D native SQL
  `Array(T)` over every scalar element type.
- **Physical types:** `I16`, `I32`, `I64` (`Int64`, narrow `Decimal` with `p ≤ 18`, `Date`,
  `Timestamp`, `TimestampTz`), `I128` (wide `Decimal` with `19 ≤ p ≤ 38`, `Uuid`), `F32`, `F64`,
  `Bool`, `Text` (`Text` and encoded `Array(T)` values), `Json`, `Bytes`.
- **Catalog objects & schema evolution ([ADR-0020](adr/0020-stable-column-ids-and-schema-evolution.md),
  [ADR-0093](adr/0093-persisted-sql-views-set-operations-and-recursive.md),
  [ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md),
  [ADR-0099](adr/0099-id-based-catalog-dependency-graph-view-expansion.md)):**
  The versioned catalog persists tables, user namespaces (`CREATE`/`DROP SCHEMA` + `search_path`),
  views (`CREATE [OR REPLACE] VIEW`), and non-transactional sequences (`SEQUENCE`/`SERIAL`/
  `IDENTITY`). Table columns carry stable `ColumnId`s independent of positional display order so
  adding, dropping, or renaming columns records a catalog version change without rewriting existing
  run files.
- **Keys and row identity ([ADR-0025](adr/0025-encoded-keys-and-composite-primary-keys.md),
  [ADR-0059](adr/0059-tables-without-a-primary-key-via-optional-tree.md),
  [ADR-0090](adr/0090-consolidate-primary-key-onto-ordered-unique.md)):**
  Every row receives a monotonic per-table `RowId` sequence. Primary keys (single or composite, up
  to 16 columns) are stored as a catalog-owned ordered unique index (`TableDef::primary_key_index`,
  `Tree::Index(pk_id)`). Tables without a primary key have `primary_key_index: None` and address
  rows directly by `RowId`.

## 4. Transaction & MVCC Core

### Snapshot Isolation & Two GC Horizons

RizzDB implements Snapshot Isolation with First-Committer-Wins (FCW) conflict detection
([ADR-0006](adr/0006-snapshot-registry-and-gc-horizon.md),
[ADR-0017](adr/0017-conflict-table-and-two-horizons.md)):

- **Snapshot pins (`SnapshotRegistry`):** Every active `Txn` (`ReadWrite`), `ReadTxn` (`ReadOnly`),
  and internal background job (`Maintenance(Build | Checkpoint)`) holds a pin at its `read_ts`.
  To keep MVCC horizons and `ConflictTable` growth bounded, `PinPolicy::read_write_limit` enforces
  a default 15-minute maximum age on open read-write transactions (after which the transaction is
  aborted on its next operation or commit).
- **Two horizons:**
  - **Conflict horizon** — oldest live `ReadWrite` pin (or `visible_ts`). Drives pruning of
    `ConflictTable`, which tracks recently committed row/key/table changes since the conflict
    horizon.
  - **Version horizon** — oldest live pin of any kind (`version ≤ conflict`). Drives pruning of
    obsolete MVCC row versions, authority coverage, and representation history.
- **Read-your-writes & savepoints ([ADR-0056](adr/0056-catalog-persistence-for-sql-defaults-and-check.md)):**
  Uncommitted mutations live in a transaction-local write buffer overlaid on snapshot reads.
  `SAVEPOINT`, `RELEASE SAVEPOINT`, and `ROLLBACK TO SAVEPOINT` unwind the transaction's undo log
  (both DML writes and staged DDL).

### Group Commit & Three Watermarks

The commit pipeline decouples WAL append ordering, durable `fsync`, and in-memory visibility
([ADR-0023](adr/0023-group-commit-and-watermarks.md)):

```mermaid
flowchart TD
    commit["Txn::commit()"] --> prep["1. Prepare (outside locks) — row/patch after-images, index deltas, uniqueness"]
    prep --> seq["2. Sequence (under COMMIT lock) — FCW check vs ConflictTable, assign commit_ts, append WAL, enqueue Pending"]
    seq -->|"advances assigned_ts"| dur["3. Durability Leader (outside COMMIT lock) — flat-combining WAL sync; Sync followers wait on condvar"]
    dur -->|"advances durable_ts"| pub["4. Ordered Publish (under COMMIT lock) — drain queue in commit_ts order, apply to touched tables & sync indexes"]
    pub -->|"advances visible_ts"| vis["Visible to new snapshots"]
```

- `visible_ts ≤ assigned_ts` and `durable_ts ≤ assigned_ts`.
- `Durability::Sync` (default) never publishes or acknowledges a commit until `durable_ts` covers
  it. `Durability::Async` publishes immediately for read-your-writes; `Engine::sync()` flushes all
  assigned commits to disk.
- A WAL or non-replayable manifest sync failure **poisons** the engine so no subsequent commit can
  reuse an ambiguous timestamp or silently diverge from disk state.

### Transactional DDL

Catalog DDL inside an explicit transaction (`CREATE/ALTER/DROP TABLE`, `CREATE/DROP INDEX`) never
touches the WAL or published catalog until commit
([ADR-0060](adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)):

- The first DDL statement initializes a transaction-private `StagedCatalog` overlay with
  deterministic virtual `TableId`/`IndexId`s and ephemeral in-memory authorities for newly created
  tables, allowing interleaved DDL, DML, and `ROLLBACK TO SAVEPOINT`.
- At commit inside a drained `CommitSection`, FCW verifies `latest_catalog_version == base_version`
  so every virtual ID matches its committed ID. Pure-DDL commits write one `CatalogChange::Batch`
  WAL frame; mixed DDL+DML commits write one `KIND_CATALOG_AND_COMMIT` WAL frame and advance
  `visible_ts` atomically.

### Concurrency & Lock Hierarchy

All engine locks follow a strict rank order checked in debug builds (`rizzdb_sync::locks::rank`,
[ADR-0019](adr/0019-lock-hold-invariant.md),
[ADR-0041](adr/0041-foundation-crate-and-index-crate.md)):

| Rank | Lock / Gate | Role |
| --- | --- | --- |
| `0` | `GATE` | Shared close gate acquired at outermost engine entry points ([ADR-0039](adr/0039-owned-sessions-and-engine-close.md)). |
| `1` | `CHECKPOINT_RUN` | Serializes checkpoint execution. |
| `2` | `GC` | Serializes version/conflict garbage collection passes. |
| `3` | `MAINTENANCE` | Per-representation maintenance, flush, and compaction mutexes. |
| `4` | `BULK_GATE` | Shared by normal commits; exclusive while direct `bulk_load` installs its manifest edit ([ADR-0051](adr/0051-direct-run-bulk-load-and-executor-based-parallel.md)). |
| `5` | `COMMIT` | Serialized commit section (never calls authority reads; WAL sync happens outside). |
| `6` | `MANIFEST` | Manifest edit log mutex (never acquired while `COMMIT` or `AUTHORITY` is held). |
| `7` | `AUTHORITY` | Per-table authority lock (never held together with an index lock). |
| `8` | `LSM` | LSM version-install mutex. |
| `9` | `ROOT` | Published root cells (catalog, LSM versions, representations). |
| `10` | `LEAF` | `SnapshotRegistry`, subscription queues, retire queue, durability leader. |

Outside the commit section, lock holds cap work to `WORK_BOUND = 1,024` items per hold, and readers
clone immutable `Arc`-backed roots from root cells without blocking writers or compaction.

## 5. Storage Engine: Row & Column-Primary LSM

Every table is backed by a per-table storage authority in `rizzdb-store` behind narrow traits
(`TableReader`, `ApplySink`, `DurableComponent`, `Gc`;
[ADR-0013](adr/0013-authority-interface-and-table-storage.md),
[ADR-0024](adr/0024-narrow-table-storage-traits.md),
[ADR-0091](adr/0091-move-lsm-authority-into-rizzdb-store-and-make.md)). Commits apply only to the
tables they touch.

### Trees & Source Order

An LSM table consists of up to three families of immutable trees, plus optional derived
manifest-registered segmented indexes fed from the same commit stream
([ADR-0083](adr/0083-derived-indexes-are-manifest-registered-segments.md)):

```mermaid
flowchart LR
    commit["Published Commit Stream"] --> mem["Active Memtable (Delta Log / KeyLog)"]
    commit --> segDeltas["Bounded Index Deltas (Bitmap, JSON Path, Full-Text)"]

    subgraph TableTrees["Per-Table LSM Trees (Rows and Ordered Indexes)"]
        mem -->|"freeze"| frozen["Frozen Memtables"]
        frozen -->|"flush"| l0["L0 Runs (newest-first, disjoint ts)"]
        l0 -->|"leveled compaction"| l16["L1..L6 Runs (key-sorted, disjoint keys)"]
    end

    subgraph Disk["On-Disk Files via Vfs (CRC-32C + RZ* Headers)"]
        l16 --> runFiles["{id}.run (Row or Column Format 2)"]
        segDeltas -->|"flush / merge / checkpoint"| segFiles["{id}.seg (Bitmap, JSON, 64-bit FTS)"]
        manifest["MANIFEST-* Edit Log & wal-*.log"]
    end

    runFiles -.->|"referenced by FileRef"| manifest
    segFiles -.->|"referenced by IndexSegmentRef"| manifest
```

- `Tree::Rows` — `RowId.sequence` → versioned row image (or partial-column patch,
  [ADR-0027](adr/0027-partial-column-update-records.md)).
- `Tree::Index(id)` — ordered index entries (`encoded_tuple || seq` → `RowId.sequence`,
  [ADR-0029](adr/0029-ordered-secondary-indexes-as-table-trees.md)), used for both the table's
  primary-key ordered unique index (`TableDef::primary_key_index`,
  [ADR-0090](adr/0090-consolidate-primary-key-onto-ordered-unique.md)) and ordered secondary indexes.

Each tree spans an active memtable (delta log for `Rows`; `KeyLog` for `Index`), frozen
memtables awaiting flush, and 7 on-disk levels (`L0`–`L6`):

- **L0** stores runs newest-first with disjoint timestamp ranges.
- **L1–L6** store runs sorted by key with disjoint key ranges.
- **Source order invariant:** for any key, every entry in a newer source (`active memtable → frozen
  memtables → L0 newest..oldest → L1 → ... → L6`) has a strictly greater `commit_ts` than entries
  in older sources.

On-disk reads share a bounded `BlockCache` and a bounded open-file descriptor cache (`RunFiles`,
[ADR-0043](adr/0043-bounded-open-run-files.md)).

### Read Path & MVCC Visibility

Every read pins a snapshot `read_ts` and clones immutable `Arc`-backed roots from root cells
without blocking writers or compaction. Lookups and scans resolve the latest version with
`commit_ts ≤ read_ts` by layering uncommitted transaction writes on top of source-ordered storage:

```mermaid
flowchart TD
    req["Read / Scan at snapshot read_ts"] --> overlay{"Uncommitted write in Txn buffer?"}
    overlay -->|"hit (insert/update/delete)"| own["Return Txn own write or tombstone"]
    overlay -->|"miss"| path{"Access Path"}

    path -->|"PK / Ordered Index"| keyResolve["Tree::Index — resolve RowId at commit_ts ≤ read_ts"]
    path -->|"Bitmap / FTS / JSON Bitmap"| idxResolve["RoaringBitmap candidates + MVCC commit overlay"]
    path -->|"Table Scan"| rowScan["Scan Tree::Rows (overlap-only merge for Column runs)"]

    keyResolve --> rowLookup["Lookup RowId in Tree::Rows"]
    idxResolve --> rowLookup

    subgraph StorageRead["Source-Ordered MVCC Resolution (newest → oldest, first commit_ts ≤ read_ts)"]
        rowLookup --> memR["1. Active & Frozen Memtables"]
        memR -->|"miss / patch"| l0R["2. L0 Runs (newest → oldest, Bloom filter + BlockCache)"]
        l0R -->|"miss / patch"| l16R["3. L1..L6 Runs (binary search key range + BlockCache)"]
    end

    rowScan --> StorageRead
    l16R --> result["Visible row image (or absent if tombstoned)"]
```

Partial-column patches ([ADR-0027](adr/0027-partial-column-update-records.md)) stop descending as
soon as all requested projected columns are resolved against a base row version.

### Row Runs vs. Column-Primary Runs

- **Row and Ordered-Index Runs ([ADR-0014](adr/0014-lsm-row-store.md), [ADR-0090](adr/0090-consolidate-primary-key-onto-ordered-unique.md)):**
  16 KiB data blocks with key-prefix compression + LZ4 (Format 3) or tuple-prefix + zigzag delta +
  LZ4 (Format 4), per-block CRC-32C trailers, and per-run XXH64 Bloom filters (10 bits/key). Block
  indexes, Bloom filters, and format-2 group directories are served through `BlockCache` (evictable
  under the cache budget with per-section CRC-32C verification on reload), leaving only O(1)
  pinned descriptor state per open run.
- **Column-Primary Runs (Format 2, [ADR-0015](adr/0015-column-primary-tables.md),
  [ADR-0034](adr/0034-column-run-format-v2-and-no-merge-scan.md)):**
  Organize `Tree::Rows` into row groups with per-column zone maps (min/max/nullability) so scans
  skip non-matching groups and merge only overlapping row-id ranges. Each column chunk selects from
  12 typed encodings with per-chunk CRC-32C:

  | Encoding | Physical Types | Notes |
  | --- | --- | --- |
  | `For` | `I64` | Order-preserving Frame-of-Reference bit-packing over biased `i64`. |
  | `Delta2` | `I64` | Blocked 128-value second-difference (delta-of-delta) for timestamps/monotonic ints. |
  | `Int128` | `I128` | Fixed-width 16-byte little-endian wide `Decimal` units. |
  | `Float` / `FloatXor` | `F64` | Raw canonical `f64` bits or blocked 128-value Gorilla/Chimp XOR bitstream. |
  | `Bool` | `Bool` | Bit-packed validity + boolean bitmap. |
  | `Rle` | `I64`, `Bool` | Bit-packed run ends + run values. |
  | `Plain` / `Fsst` | `Text`, `Json`, `Bytes` | Offset-indexed bytes, optionally compressed with a per-chunk FSST symbol table. |
  | `Dict` / `DictFsst` | `I64`, `Text`, `Json` | Sorted unique dictionary (plain or FSST-compressed) + bit-packed codes. |
  | `JsonShredded` | `Json` | Automatic dynamic JSON subcolumn shredding with per-path zone maps + lossless residual ([ADR-0049](adr/0049-json-dynamic-subcolumns-sql-path-expressions-and.md)). |

### Direct-Run Bulk Load

For empty LSM tables (`Row` or `Column`) with no secondary indexes, `Engine::bulk_load` encodes
incoming batches in parallel across `Executor` workers directly into deep (`L6`) `Rows` and
primary-key `Tree::Index(pk_id)` runs at `load_ts = t0 + 1`, installs them in one atomic manifest
edit under `BULK_GATE`, and advances the WAL watermark without per-row WAL or L0 compaction
amplification ([ADR-0051](adr/0051-direct-run-bulk-load-and-executor-based-parallel.md)). Callers
can require all-or-nothing `BulkLoadMode::DirectOnly` or allow `BulkLoadMode::BestEffort` fallback
to WAL-logged 5,000-row MVCC batches when a table is non-empty, has secondary indexes, or is racing
a concurrent writer or backup hold.

## 6. Secondary Indexes & Search

RizzDB provides four index families, all enforcing exact MVCC snapshot isolation:

| Index Family | SQL Syntax | Storage & Maintenance | Query Capabilities |
| --- | --- | --- | --- |
| **Ordered** ([ADR-0029](adr/0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0030](adr/0030-online-index-build-and-representation-drops.md)) | `USING ORDERED (c1 ASC, c2 DESC)` / `UNIQUE` | LSM `Tree::Index(id)` stored and compacted with the table; online background build (`IndexBuildState`) with catch-up before publication. | Equality prefix, range scans, `IN`-list multi-seeks, `UNIQUE` enforcement, `ORDER BY ... LIMIT` pushdown. |
| **Bitmap / Facet** ([ADR-0031](adr/0031-bitmap-dirty-only-on-change.md), [ADR-0032](adr/0032-filtered-facet-counts-and-bitmap-selection.md), [ADR-0033](adr/0033-multi-column-bitmap-indexes-and-bands.md), [ADR-0044](adr/0044-a-facet-request-s-range-answered-by-a-banded.md), [ADR-0083](adr/0083-derived-indexes-are-manifest-registered-segments.md)) | `USING BITMAP (cat, brand, price BANDS (...))` | Manifest-registered base + delta `.seg` files (32 KiB CRC-32C blocks cached in `BlockCache`) with bounded in-memory signed `pmap`/`pbitmap` deltas; flushed and merged in the background without rebuilding on crash. | Multi-column `AND`/`OR` candidate filtering, disjunctive facet counts, numeric range bands. |
| **Full-Text Search** ([ADR-0046](adr/0046-persistent-full-text-indexes-and-lazy-disk.md), [ADR-0052](adr/0052-sql-full-text-search-predicates-and-bm25-ranking.md), [ADR-0083](adr/0083-derived-indexes-are-manifest-registered-segments.md)) | `USING FULLTEXT (title, body, specs)` | Manifest-registered base + delta `.seg` files with native 64-bit `RowId` postings, chunked doc-length blocks, and front-coded dictionary blocks served through `BlockCache` (`columns[0]` 2× title boost); bounded in-memory signed delta + per-txn MVCC overlay. | Exact Okapi BM25 with Block-Max WAND top-K, `"exact phrase"`, edit-distance-1 typo fallback, SQL `fts_match` / `MATCH ... AGAINST` / `bm25()`. |
| **Dynamic JSON Path Bitmap** ([ADR-0049](adr/0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0083](adr/0083-derived-indexes-are-manifest-registered-segments.md)) | `IndexKind::JsonBitmap` | Manifest-registered base + delta `.seg` files keyed by `(dot_path, typed_scalar)` over a `JSON` column with native 64-bit `RowId` bitmaps served through `BlockCache`; bounded in-memory signed delta and exact MVCC rechecks. | Selective JSON path equality/range predicates and dynamic JSON facet counts. |

## 7. Durability, On-Disk Layout, Maintenance & Backup

### On-Disk Directory Layout

Every binary file in a database directory follows the unified `RZ*` magic-header convention with a
format version byte at offset 7 and end-to-end CRC-32C checksums
([ADR-0018](adr/0018-wal-v2-manifest-v2-and-io.md),
[ADR-0036](adr/0036-manifest-edit-log.md),
[ADR-0053](adr/0053-unified-rz-on-disk-magic-headers-and-format.md),
[ADR-0083](adr/0083-derived-indexes-are-manifest-registered-segments.md)). Unknown or older format
versions fail fast with `Error::UnsupportedFormat`.

| File Pattern | Header Magic | Role |
| --- | --- | --- |
| `LOCK` | — | Exclusive directory lock preventing concurrent opens ([ADR-0038](adr/0038-vfs-directory-lock-and-export.md)). |
| `MANIFEST-<n:020>` | `RZMAN\0\0\x09` | Append-only manifest edit log (periodic compacted snapshots) recording live file references (`FileRef { id, len, footer_crc }`), LSM levels, derived `index_segments`, per-table and per-index `replay_from` watermarks, and file-id leases. |
| `wal-<ts:020>.log` | `RZWAL\0\0\x07` | Logical write-ahead log segments (default 64 MiB; optional preallocation) carrying committed DML and DDL records. |
| `<id:020>.sys` | `RZSYS\0\0\x01` | System component: catalog history and `next_txn_id` (32 B `RZFT` footer). |
| `<id:020>.tbl` | `RZTBL\0\0\x01` | Full-state table component snapshot (32 B `RZFT` footer). |
| `<id:020>.run` | `RZRUN\0\0\x01` | Immutable LSM run file — row, key, ordered-index, or columnar (64 B `RZRF` footer). |
| `<id:020>.seg` | `RZSEG\0\0\x01` | Immutable derived index segment file — bitmap/facet, dynamic JSON path bitmap, or 64-bit full-text (48 B `RZSF` footer). |
| `<id:020>.blb` | `RZBLB\0\0\x01` | Immutable out-of-row blob file storing non-key `Text`/`Json`/`Bytes` values larger than `inline_value_threshold` (default 4 KiB, up to 1 GiB) in 1 MiB CRC-32C chunks (32 B `RZBF` footer; [ADR-0089](adr/0089-out-of-row-blob-storage-for-large-values.md)). |
| `lost-*.report` / `.done` | `RZLOST\0\x01` | Recorded recovery loss report when operator policy stops before a corrupted WAL tail. |

Immutable `<id:020>.<ext>` files are written in place, synced, and only become live when referenced
by a synced manifest edit (or, for `.blb` files, by a durable WAL commit until the next checkpoint
registers them); unreferenced files are cleaned up as orphans on open or after active manifest holds
drop.

### Crash Recovery

On `Engine::open`:
1. Acquire `LOCK` and locate the newest valid `MANIFEST-*` (falling back past an incomplete
   tail edit or torn newer manifest).
2. Validate every referenced `.sys`, `.tbl`, `.run`, `.seg`, and `.blb` file against its `FileRef`
   length and footer CRC (reading only footers and metadata sections; data blocks and blobs load
   lazily).
3. Replay WAL segments from `min(replay_from)` across tables and derived index segments, validating
   record integrity, reconstructing in-memory catalog, memtables, and index deltas (spilling to
   bounded delta `.seg` files if the replayed tail exceeds the delta threshold, with no full index
   rebuild), and validating and manifest-registering any WAL-committed `.blb` files not yet listed
   in `MANIFEST-*`.
4. Delete unreferenced orphan files.

### Background Maintenance & Online Backup

- **Self-driving maintenance ([ADR-0037](adr/0037-change-driven-storage-policy.md),
  [ADR-0042](adr/0042-maintenance-driver.md)):** Change-volume policies schedule
  memtable flushes, leveled L0→L6 compactions (zero `.blb` reads; run headers track referenced
  `.blb` IDs), checkpoints (truncating old WAL segments), version/conflict/blob GC, and online
  ordered-index builds as incremental `Step` tasks on the `Executor`. Operators can also trigger
  explicit `CHECKPOINT` and `COMPACT` SQL statements
  ([ADR-0054](adr/0054-sql-checkpoint-and-compact-maintenance.md)).
- **Online backup ([ADR-0040](adr/0040-online-backup.md)):** Acquires a `FileHold` on the current
  manifest `M` and a blob-GC hold (preventing GC from deleting `M`'s files, WAL-committed `.blb`
  files, or WAL segments past `M.min_replay_from`), seals the current WAL segment at
  `backup_ts = T` (coordinated against direct `bulk_load`), copies all immutable files (including
  unmanifested `.blb` files committed at `≤ T`) and sealed WAL segments outside engine locks, and
  writes `MANIFEST-*` last so an interrupted backup is never mistaken for a valid database.

## 8. SQL Frontend, Planner & Query Engine

Query execution flows from `rizzdb-sql` through `rizzdb-exec` over an MVCC snapshot; `rizzdb-query` is the entry that parses, binds and runs a statement ([ADR-0087](adr/0087-sql-is-the-one-query-entry-the-builder-query.md)):

```mermaid
flowchart TD
    sqlText["SQL Text"] --> parse["Lexer & Parser (rizzdb-sql) — bounded by the Limit table (ADR-0066)"]
    parse --> bind["Binder (rizzdb-sql) — CatalogLookup → bound plan"]
    bind --> prep["Prepare (rizzdb-exec) — plan tree: joins, aggregates, subqueries, writes; cached by text, parameter types and catalog version"]
    prep --> access["Access paths (rizzdb-exec, chosen at execution from parameter values) — key points and ranges, ordered indexes, bitmap and JSON-path candidates, full-text, table scans with pushed ranges"]
    access --> exec["Execution (rizzdb-exec) — columnar Batches through the plan tree, QueryCtx (ADR-0080)"]

    snap["MVCC Snapshot & Uncommitted Overlay"] -.-> bind
    snap -.-> exec
    guard["Statement: QueryMemoryPool account, deadline, cancel"] -.-> exec
```

- **Vectorized batches ([ADR-0021](adr/0021-columnar-query-results.md)):** Operators exchange
  typed columnar `Batch` chunks rather than row-by-row `Vec<Value>` allocations.
- **Bounded memory & cooperative cancellation:** A single per-database `rizzdb_core::MemoryManager`
  ([ADR-0088](adr/0088-unified-memorymanager-for-engine-query-txn-spill.md)) tracks all engine
  caches (`BlockCache`, `RowCache`), write buffers, resident metadata, transaction spill buffers,
  maintenance/recovery work, and query memory under `LsmConfig::memory_budget`, shrinking caches
  under pressure before failing queries. Read queries reserve memory from a shared
  `QueryMemoryPool` (`MemoryReservation`) attached to that `MemoryManager`: blocking operators
  (`ORDER BY`, `DISTINCT`/`UNION`, `HashAggregate`, and `HashJoin`) spill to CRC-32C-checked
  `Vfs` temp files (`query-spill-*.tmp`, deleted on drop and swept on recovery) via non-latching
  reservations when their working set exceeds the budget, and unspillable allocations fail cleanly
  with `MemoryBudgetExceeded` instead of OOMing. Each statement is an explicit `rizzdb_query::Statement` (memory account, deadline,
  cancel flag, disconnect check, statement time) passed to the entry points and entered on the
  transaction (`Txn::enter_statement`), where storage polls it across scans, filters and
  `LIKE` matching ([ADR-0080](adr/0080-explicit-query-context-one-memory-reservation.md)); no
  thread-local carries per-statement state (`cargo xtask check-disallowed`). Buffers that
  `rizzdb-txn` fills for a whole key or index range are charged to the statement through
  `rizzdb_core::ReadBudget` (refunded when the read returns). Primary-key and
  ordered-index ranges stream to the executor as bounded `RowId`-ordered batches through
  `rizzdb_txn::RowCursor` ([ADR-0067](adr/0067-pull-based-row-cursors-for-key-and-ordered-index.md));
  `cargo xtask check-disallowed` rejects a whole-range read above `rizzdb-txn` that does not
  give its bound in a `// whole-read:` marker.
- **FTS and JSON pushdowns as scans:** a full-text match or JSON-path test or read is pushed
  into the table's scan or index read, which yields the statement's columns plus one computed
  column per pushed call (match flag, BM25 score, extracted path).
- **Virtual system catalogs ([ADR-0057](adr/0057-virtual-pg-catalog-and-information-schema-views.md)):**
  `pg_catalog.*` and `information_schema.*` tables are synthesized on demand from the active MVCC
  catalog snapshot so PostgreSQL clients and ORMs (`psql`, `psycopg`, `sqlx`, SQLAlchemy, Drizzle)
  introspect schemas transactionally. To the new engine they are ordinary scan sources of its
  `Storage`, and catalog functions are a `QueryCtx` capability over the statement's catalog
  snapshot ([ADR-0079](adr/0079-one-logical-plan-algebra-staged-optimizer-and.md)); object-identifier columns compare with quoted integers.

## 9. Deployment Modes & Client Interfaces

- **Hosted Server (`rizzdb-server`, [ADR-0055](adr/0055-server-scram-sha-256-auth-and-safe-default.md),
  [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md),
  [ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md)):**
  - Implements PostgreSQL v3.0 wire protocol: `Simple` and `Extended` query (`Parse`/`Bind`/
    `Describe`/`Execute`/`Close`/`Flush`/`Sync`), streaming `DataRow`, `COPY FROM STDIN` and
    streaming `COPY TO STDOUT` (`text`/`csv`), and pooler session commands (`SET`/`SHOW`/
    `RESET ALL`/`DISCARD ALL`/`DISCARD SEQUENCES`/`DEALLOCATE`).
  - Defaults to `SCRAM-SHA-256` authentication, optional `rustls` TLS (`tls` feature, enabled by
    default via `SSLRequest`), bounded connection and pre-auth caps (`128` / `32`),
    auth/connection/idle-in-transaction/statement timeouts (`10 s` / `1 h` / `5 m` / `30 s`), and a
    `256 MiB` shared `QueryMemoryPool`.
  - Each client connection owns a `rizzdb_txn::Session` so disconnects or idle-in-transaction
    timeouts immediately roll back open transactions and release MVCC snapshot pins.
  - Exposes an HTTP `/metrics` endpoint, gated online `BACKUP` / `CHECKPOINT` / `COMPACT` /
    `VERIFY DATABASE`, and offline `rizzdb-server verify --data <dir>` ([ADR-0092](adr/0092-online-consistency-checker-and-background.md)).
- **Embedded Rust Library (`rizzdb`, [ADR-0050](adr/0050-minimal-runtime-dependency-surface-and-optional.md)):**
  - Exposes `Database`, `Connection`, `PreparedStatement`, `bulk_load`, `backup`, `verify`, and
    metrics with minimal runtime dependencies (zero TLS, HTTP, or experimental dependencies),
    suited for container-free local testing and self-contained Rust services.

## 10. Verification Architecture

Because I/O, time, and scheduling sit behind `Vfs`, `Clock`, and `Executor`
([ADR-0011](adr/0011-deterministic-io-and-simulation.md)), the same engine code runs
under:

- **MVCC reference-model & Snapshot Isolation checks** ([`tests/model`](../tests/model), black-box SI histories).
- **SQL & storage differentials** against SQLite and PostgreSQL across row and column storage.
- **Deterministic crash & fault simulation** using `SimVfs` (bit rot, `ENOSPC`, torn writes, I/O
  errors) and `SimClock`.
- **Concurrency model checking** via `loom` (WAL, caches, commit pipeline, index state transitions)
  and `shuttle` (deterministic PCT schedules over `EngineInner` + `SimVfs`, and the seeded
  `SimExecutor` that schedules all background tasks, drivers and simulated time from one seed).
- **Fuzzing** via `cargo-fuzz` over SQL, `pgwire`, HTTP, and all on-disk binary decoders.

See the [Testing & Verification Guide](testing.md) for test tier placement, commands, and closeout budgets.
