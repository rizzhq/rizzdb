# RizzDB Roadmap

- **Status:** Living backlog (created 2026-11-30). Replaces the fixed P4/P5 milestone plans
  ([p4-plan.md](p4-plan.md) is kept as historical context).
- **Baseline:** P0–P3 closed (P3, consolidation, Phases 28–30b, on 2026-11-30), with
  `p3-close-1` ([phase-30b-results.md](experiments/phase-30b-results.md)) as the current
  measured baseline on the GCE host (`c3-standard-4-lssd`).
- **How this file is maintained** (see [development-process.md](development-process.md#roadmap-workflow)):
  1. **Pick:** mark the item `In progress (Phase NN)` here and create `docs/specs/phase-NN-<slug>.md`
     citing its roadmap ID.
  2. **Close:** close the phase spec with its `## Outcome`, then update the item's status here to
     `Done` or `Partial` (listing what remains), linking the spec. Update `README.md` if
     architecture or public capabilities changed.
  3. **Split:** if a remaining sub-scope grows into its own workstream, promote it to a new ID.

## Status overview

Statuses: `Planned` (not started) · `In progress` (active phase) · `Partial` (first wave shipped,
follow-ups remain) · `Done` (complete).

| ID | Area | Topic | Depends on | Status | Phase / Spec |
| --- | --- | --- | --- | --- | --- |
| `Q1` | Query Engine | Logical plan, rewrites & cost-based access paths | — | **Done** | [Phase 31](specs/phase-31-logical-plan-and-cost-model.md) |
| `Q2` | Query Engine | Streaming physical operators & batch representation | `Q1` | **Partial** | [Phase 32](specs/phase-32-streaming-operators.md) |
| `Q3` | Query Engine | Hash join & join planning | `Q2` | **Partial** | [Phase 33](specs/phase-33-hash-join-and-logical-exec.md) |
| `Q4` | Query Engine | Read path & point-read tuning | — | **Partial** | [Phase 43](specs/phase-43-bulk-load-pk-uniqueness-fast-path.md) |
| `E1` | Event Analytics | `bitmapist`-style event & cohort analytics | — | **In progress** | [Phase 50](specs/phase-50-event-store-chunk-persistence.md) |
| `S1` | SQL Frontend | Core SQL parser, binder, executor & DDL/DML | `Q1`, `Q3` | **Done** | [Phase 47](specs/phase-47-ctes-and-subqueries.md) |
| `S2` | SQL Frontend | `sqllogictest` corpus & SQLite/model differentials | `S1` | **Done** | [Phase 48](specs/phase-48-sqllogictest-and-differentials.md) |
| `N1` | Facade & Server | Public embedding facade crate (`rizzdb`) | — | **Partial** | [Phase 35](specs/phase-35-facade-and-pgwire-server.md) |
| `N2` | Facade & Server | Standalone server & PostgreSQL wire protocol | `S1`, `N1` | **Partial** | [Phase 35](specs/phase-35-facade-and-pgwire-server.md) |
| `R1` | Robustness | Resource bounds, memory/fd caps & backpressure | — | **Planned** | — |
| `R2` | Robustness | Verification gaps (crash loops, fuzzing, loom, faults) | — | **Planned** | — |
| `B1` | Benchmarks | Standing comparison table (PG, SQLite, DuckDB) | — | **Partial** | [Phase 41](specs/phase-41-embedded-oltp-benchmark.md) |
| `B2` | Benchmarks | Query/scale benchmarks & build tuning (`lto = "thin"`) | `Q3` | **Planned** | — |
| `P1` | Scaling | Single-node partitions & partition pruning | — | **Planned** | — |
| `P2` | Scaling | Primary-follower replication | `P1` | **Planned** | — |
| `X1` | Extensions | Future index families (JSON-path, FTS, vector, geo) | — | **Planned** | — |
| `X2` | Extensions | Extension framework & serializable isolation / savepoints | — | **Planned** | — |

---

## 1. Query Engine

Making RizzDB able to plan and execute rich analytical and transactional queries cleanly, using
DataFusion, Arrow and DuckDB as design and performance references.

- **`Q1` — Logical plan, rewrites & cost-based access paths** · **Done** ([Phase 31](specs/phase-31-logical-plan-and-cost-model.md))
  - *Done:* Typed `LogicalPlan` IR (`Scan`, `Filter`, `Project`, `Aggregate`, `Sort`, `Limit`,
    `Join`), 3-valued logic rewrites (`optimize`), cost-based access-path selection (amending
    [ADR 0032](adr/0032-filtered-facet-counts-and-bitmap-selection.md), closing the 50 %
    column-lookup miss), and light-query PK fast path.
- **`Q2` — Streaming physical operators & batch representation** · **Partial** ([Phase 32](specs/phase-32-streaming-operators.md)) · *(depends on: `Q1`)*
  - *Done:* Pull-based streaming operators (`FilterProjectOp`, `TopKOp`, `SortOp`), typed
    `MIN`/`MAX` kernels, stripped residual filters for `Scan::RowPoint` and `Scan::OrderedIndex`.
  - *Remaining:* RLE/DICT encoded filters where a workload benefits; batch validity
    representation (`Vec<bool>` vs. packed bitmaps, ADR 0009) and Arrow boundary decision;
    single-threaded vs. parallel (morsel/partitioned) execution (P3 close showed a 4.7–9.8× gap
    to 4-thread DuckDB on 10 M analytics vs. 2.3–2.7× at 1 thread).
- **`Q3` — Hash join & join planning** · **Partial** ([Phase 33](specs/phase-33-hash-join-and-logical-exec.md)) · *(depends on: `Q2`)*
  - *Done:* Memory-bounded `Inner`/`Left`/`Semi`/`Anti` hash joins (`Error::MemoryBudgetExceeded`),
    cardinality-based build-side choice, general `LogicalPlan` executor (`execute_logical`),
    nested-loop differential oracle.
  - *Remaining:* Multi-way join reordering, optional spill-to-disk above memory budget, DuckDB
    join differentials.
- **`Q4` — Read path & point-read tuning** · **Partial** ([Phase 36](specs/phase-36-oltp-read-path-and-prepared-statements.md), [Phase 37](specs/phase-37-projected-pk-reads-and-embedded-wal.md), [Phase 38](specs/phase-38-mvcc-pk-row-cache.md), [Phase 39](specs/phase-39-range-scan-fast-path.md), [Phase 40](specs/phase-40-reader-range-scan-and-batched-cache.md), [Phase 42](specs/phase-42-zero-alloc-pk-reads-and-direct-batch.md), [Phase 43](specs/phase-43-bulk-load-pk-uniqueness-fast-path.md)) · *(independent)*
  - *Done:* O(1) intrusive-list `BlockCache` LRU with fast key hasher; stack-slice memtable
    lookups and reverse-order `KeyLogRoot::newest_at` early-exit; O(1) `[min_key, max_key]`
    short-circuits on `KeyLogRoot`, `KeyRun`, and `Levels` + zero-`Arc::clone` `Txn::insert`
    (bulk load 134–184k rows/s, Column-primary 0.98× parity with SQLite); bounded
    `KeyLogRoot::cursor_bounded` / `MergeCursor::with_bounds` (with L1+ bound pruning and
    single-source `find_min`); zero-alloc `KeyLogCursor::next` fast path, `MemKey` in `MemCursor`,
    and `MergeCursor::next_key_into`; intra-block sequential hint (`Block::search_from`) in
    `RunHandle::get_sorted`; inlined `Block`/`RunCursor` hot accessors; zero-clone `key_chunk`
    with shard-batched, scan-resistant `RowCache::get_batch` and zero-resort `scan_range` on
    clean reads (100-row RO range scan p50 53–54 µs); zero-clone `Txn::get_by_pk_projected`
    / `get_by_pk` (in-txn p50 0.6 µs, faster than SQLite's 0.7 µs; 903–940k ops/s);
    direct-to-`ResultBatch` `PreparedSql` PK point (440–452k ops/s, p50 1.5 µs — 1.58× faster
    than SQLite) and range-scan (13.4k ops/s, p50 66.7 µs) fast paths; MVCC-safe 16-shard O(1)
    LRU `RowCache` (`LsmConfig::row_cache_bytes`, async mixed OLTP 7.2× faster than SQLite).
  - *Remaining:* Closing the remaining ~54 µs vs ~18 µs 100-row range-scan gap vs. SQLite
    (e.g. PK-clustered in-memory index / sorted PK cache); descending ordered-index scan with
    `LIMIT`; point-read memtable bound on large memtables.

---

## 2. Event & Cohort Analytics (`bitmapist`-style)

Optimizing for high-rate event marking and fast set-algebra analytics over user sets
([suggestions.md](suggestions.md), 2026-11-29).

- **`E1` — Event & cohort analytics** · **Done** ([Phase 49](specs/phase-49-event-and-cohort-analytics.md), [Phase 50](specs/phase-50-event-store-chunk-persistence.md), [Phase 51](specs/phase-51-bytes-and-event-lru.md))
  - *Done:* Native `DataType::Bytes` (`BLOB`/`BYTEA`, WAL/LSM/SQL/pgwire); full roaring set-algebra
    on `PBitmap` (`and`, `or`, `xor`, `andnot`, zero-materialization `or_len`/`xor_len`/`andnot_len`,
    per-chunk serialization); durable `EventStore` (`rizzdb::events`, `Database::events`,
    `Database::events_lazy`) persisted as raw binary roaring chunks
    `(event, bucket, chunk, card, data BLOB)` with hot/cold LRU eviction + O(1) lazy PK-prefix
    loading, `Durability::Sync`/`Async` + `flush()`, `TimeBucket` calendar helpers, idempotent
    `mark`/`mark_batch`/`unmark`, `EventExpr` algebra, and `CohortTable` retention matrices;
    repeatable `rizzdb-experiment events-cohort` benchmark (**272k marks/s** Sync, **791k marks/s**
    Async + flush, **0.29 ms** eager reopen / O(1) lazy open, **751 µs** for a full 12×8 retention
    cohort table).

---

## 3. SQL Frontend

- **`S1` — Core SQL parser, binder, executor & DDL/DML** · **Done** ([Phase 34](specs/phase-34-sql-frontend.md), [Phase 36](specs/phase-36-oltp-read-path-and-prepared-statements.md), [Phase 44](specs/phase-44-sql-expressions-and-pagination.md), [Phase 45](specs/phase-45-ddl-and-having.md), [Phase 46](specs/phase-46-select-expressions-case-and-functions.md), [Phase 47](specs/phase-47-ctes-and-subqueries.md)) · *(depends on: `Q1`, `Q3`)*
  - *Done:* Zero-dependency SQL lexer, recursive-descent parser (`MAX_EXPR_DEPTH = 64`), binder
    (with ADR 0026 `Decimal`/`Date`/`Timestamp` support), positional `$1, $2, ...` parameters and
    `PreparedSql`, O(1) PK fast-paths for `SELECT`/`UPDATE`/`DELETE`, and executor for `SELECT`
    (with or without `FROM`, `WITH` CTEs, derived tables, `[NOT] IN (SELECT ...)`,
    `[NOT] EXISTS (SELECT ...)`, scalar subqueries, joins, aggregates, `GROUP BY`, `HAVING`,
    `ORDER BY`, `DISTINCT`, `LIMIT`/`OFFSET`, `[NOT] IN`, `[NOT] LIKE`, `[NOT] BETWEEN`,
    `CASE WHEN`, arithmetic expressions, scalar functions `COALESCE`/`NULLIF`/`ABS`/`LOWER`/
    `UPPER`/`LENGTH`/`TRIM`/`SUBSTR`), `EXPLAIN [LOGICAL]`, `INSERT`, `UPDATE` (with checked
    `+`/`-`/`*`/`/` arithmetic expressions), `DELETE`, `TRUNCATE`, `CREATE TABLE`,
    `DROP TABLE [IF EXISTS]`, `ALTER TABLE ADD/DROP/RENAME COLUMN`,
    `CREATE [UNIQUE] INDEX [USING BITMAP|ORDERED]`, `DROP INDEX`.
- **`S2` — SQL verification corpus** · **Done** ([Phase 48](specs/phase-48-sqllogictest-and-differentials.md)) · *(depends on: `S1`)*
  - *Done:* Zero-dependency `sqllogictest` (`.slt`) runner + 4 corpus files (`01_crud_and_ddl`,
    `02_predicates_and_3vl`, `03_joins_aggregates_and_having`, `04_expressions_ctes_and_subqueries`)
    verified across `Reference`, `Lsm`, and `Column` storage engines; seeded randomized SQL
    differential against `rizzdb-model` (`RIZZDB_SEED` reproducible); 31-query cross-engine SQL
    differential against SQLite 3.

---

## 4. Embedding Facade, Server & Network Protocol

- **`N1` — Public embedding facade crate (`rizzdb`)** · **Partial** ([Phase 35](specs/phase-35-facade-and-pgwire-server.md), [Phase 36](specs/phase-36-oltp-read-path-and-prepared-statements.md), [Phase 37](specs/phase-37-projected-pk-reads-and-embedded-wal.md))
  - *Done:* Top-level `crates/rizzdb` hiding internal crates and `EngineInner`, exposing
    `Database`, `DatabaseConfig` (including `wal_segment_size` and `DatabaseConfig::embedded()`),
    `StorageKind`, `Connection`, `PreparedStatement` (`Database::prepare` /
    `Connection::prepare`), `QueryRows`/`NamedRow` typed column access, online `backup`, `settle`,
    and fallible `close`.
  - *Remaining:* Per-table storage choice on `CREATE TABLE` / table definition rather than only
    `DatabaseConfig`; expose `Session::read_at` and `Session::sync` on the facade; unified metrics
    and observability surface.
- **`N2` — Standalone server & PostgreSQL wire protocol** · **Partial** ([Phase 35](specs/phase-35-facade-and-pgwire-server.md)) · *(depends on: `S1`, `N1`)*
  - *Done:* Zero-dependency PostgreSQL v3.0 TCP server (`rizzdb::server`, `rizzdb-server` CLI)
    with Simple Query (`'Q'`), `SSLRequest` → `'N'`, multi-statement queries, `BEGIN`/`COMMIT`/
    `ROLLBACK`, `SET`/`SHOW`, SQLSTATE error mapping, disconnect rollback + GC pin release, and
    clean `ServerHandle::shutdown`.
  - *Remaining:* Extended Query Protocol (`Parse`/`Bind`/`Execute`/`Describe`) and prepared
    statements (for `psycopg`/`sqlx`/`tokio-postgres`), authentication & TLS, online backup
    command over the server, connection/idle-transaction timeouts, metrics endpoint.

---

## 5. Engine Robustness, Resource Bounds & Verification

Carried from post-P2 review triage ([review-triage.md](review-triage.md)) — pick items as they
become relevant for scale, long-running servers, or safety.

- **`R1` — Resource bounds, memory/fd caps & backpressure** · **Planned**
  - **LSM open-fd bound:** fd cache or coalescing small runs (50 M load currently needs raised
    `ulimit -n`).
  - **Index-attach catch-up bound:** bound catch-up by work/time rather than rounds under write
    saturation.
  - **WAL tail trim on backup export:** trim sealed segments to their last frame instead of
    exporting full 4 MiB preallocated segments.
  - **Memory & format caps:** 64 MiB manifest snapshot limit, bitmap value-code reclamation/cap,
    per-row-group byte bound, accounting for conflict table / index roots / key-log memtables
    under `memory_budget`, streaming WAL replay instead of whole-segment reads.
  - **Backpressure & durability polish:** slowdown stage and priority for stalled trees before
    `WriteStalled`; durable failure state for failed ordered-index builds; long-snapshot impact
    on GC horizon and bitmap dirty sets.
- **`R2` — Verification gaps** · **Planned**
  - Multi-writer crash loops (crashes during group commit with concurrent writers) and a
    black-box concurrency history checker.
  - Fuzzing of WAL, manifest and run decoders; Miri / sanitizer runs.
  - Additional loom models (backup vs. cleanup/close, block cache, real index build, registry
    races).
  - Stronger `SimVfs` fault injection (bit rot on synced data, persistent `ENOSPC`, errors on
    create/rename/read); self-maintaining crash-loop seeds.

---

## 6. Benchmarks, Comparisons & Build Tuning

- **`B1` — Standing comparison table** · **Partial** ([Phase 41](specs/phase-41-embedded-oltp-benchmark.md))
  - *Done:* Repeatable embedded OLTP benchmark (`rizzdb-experiment oltp-embedded` in
    `rizzdb-bench`, plain measurement build `testing: off`, smoke-checked in
    `scripts/check-bench-plain.py`) and side-by-side native `libsqlite3` comparison runner
    (`scripts/bench/oltp-compare-sqlite.py`).
  - *Remaining:* Full GCE standing comparison table ([comparison-table.md](experiments/comparison-table.md))
    driver for PostgreSQL (4-thread OLTP), SQLite (1 M rows) and DuckDB (10 M analytics) and the
    first dated GCE host column.
- **`B2` — Query/scale benchmarks & build tuning** · **Planned** · *(depends on: `Q3`)*
  - Add e-shop join queries, DataFusion comparison, the orders-shaped larger-than-memory run
    (replacing P2 criterion 7's proxy), and the `bitmapist`-style cohort workload.
  - Evaluate `lto = "thin"` on the measurement host (cross-crate inlining after `rizzdb-index`
    extraction); measure row-primary vs. column-primary on the same workload, single-commit-section
    scaling, and column-primary key-tree overhead (~43 B/row).

---

## 7. Scaling: Partitions & Replication

Formerly P5 — single-node partitioning and primary-follower replication.

- **`P1` — Single-node partitions** · **Planned**
  - Partition IDs in the public API, partitioned tables, partition pruning in the planner,
    per-partition maintenance.
- **`P2` — Primary-follower replication** · **Planned** · *(depends on: `P1`)*
  - Follower seeded from an online backup (with optional hard-link export if seeding cost demands
    it), applying the leader's WAL with bounded lag, consistent snapshot reads on followers,
    leader/follower crash loops. Revisit formal specification tooling (Quint/TLA+) for the
    replication protocol.
  - Later / exploratory: sharding, replicated logs, object storage, distributed transactions.

---

## 8. Future Index Families & Extensions

Longer-term direction (not needed by any current workload):

- **`X1` — Future index families** · **Planned**
  - JSON-path, full-text inverted, vector (ANN) with exact MVCC visibility, geospatial.
- **`X2` — Extension framework & isolation** · **Planned**
  - Versioned, capability-checked extension functions, types and index implementations.
  - Serializable isolation / predicate conflicts, savepoints (when SQL needs them).

---

## Measurement Host & Cloud Budget

- **Host:** GCE `c3-standard-4-lssd` Spot (4 vCPU, 16 GB, local NVMe, `pd-balanced`) via the
  bench gateway ([bench-gcp.md](bench-gcp.md)), one VM at a time. Larger machines require
  explicit user approval.
- **Standing spend limits** (decision-log row 65): ≤ ≈ $5 per launch, stop and ask before
  passing 75 % of an active budget window (≈ $15 for the next wave of work).
