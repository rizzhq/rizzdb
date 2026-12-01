# RizzDB Roadmap

- **Status:** Living backlog (created 2026-11-30). Replaces the fixed P4/P5 milestone plans
  ([p4-plan.md](p4-plan.md) is kept as historical context).
- **Baseline:** P0–P3 closed (Phases 28–30b, 2026-11-30), with `p3-close-1`
  ([phase-30b-results.md](experiments/phase-30b-results.md)) as the GCE baseline
  (`c3-standard-4-lssd`).
- **Workflow** ([development-process.md](development-process.md#roadmap-workflow)):
  1. **Pick:** mark the item `In progress` in the **Status overview** table below and create
     `docs/specs/phase-NN-<slug>.md` citing its ID.
  2. **Close:** close the spec with its `## Outcome`, update the table row (`Done`/`Partial`) and
     the concise notes below, and update `README.md` if architecture or public capabilities changed.
  3. **Split:** promote a growing sub-scope to a new ID.

## Up next (recommended candidates)

- **`N2` (pgwire production readiness):** Extended Query Protocol (`Parse`/`Bind`/`Execute`) for
  `psycopg`/`sqlx`/`tokio-postgres`, plus auth/TLS and connection timeouts.
- **`R1` (engine robustness):** LSM open-fd bound (50 M load currently needs raised `ulimit -n`),
  memory/format caps, and WAL tail trim on backup export.
- **`B1` (standing GCE benchmark):** Run the first dated GCE host comparison column against
  PostgreSQL, SQLite, and DuckDB ([comparison-table.md](experiments/comparison-table.md)).
- **`Q4` (remaining OLTP gap):** Close the ~54 µs vs. ~18 µs 100-row range-scan gap vs. SQLite
  (e.g. PK-clustered sorted cache) if OLTP range scans are a priority.

## Status overview

Single source of truth for status and spec links. Statuses: `Planned` · `In progress` · `Partial` ·
`Done`.

| ID | Area | Topic | Depends on | Status | Phases / Specs |
| --- | --- | --- | --- | --- | --- |
| `Q1` | Query Engine | Logical plan, rewrites & cost-based access paths | — | **Done** | [31](specs/phase-31-logical-plan-and-cost-model.md) |
| `Q2` | Query Engine | Streaming physical operators & batch representation | `Q1` | **Partial** | [32](specs/phase-32-streaming-operators.md) |
| `Q3` | Query Engine | Hash join & join planning | `Q2` | **Partial** | [33](specs/phase-33-hash-join-and-logical-exec.md) |
| `Q4` | Query Engine | Read path & OLTP point/range tuning | — | **Partial** | [36](specs/phase-36-oltp-read-path-and-prepared-statements.md)–[40](specs/phase-40-reader-range-scan-and-batched-cache.md), [42](specs/phase-42-zero-alloc-pk-reads-and-direct-batch.md), [43](specs/phase-43-bulk-load-pk-uniqueness-fast-path.md) |
| `S1` | SQL Frontend | Core SQL parser, binder, executor & DDL/DML | `Q1`, `Q3` | **Done** | [34](specs/phase-34-sql-frontend.md), [36](specs/phase-36-oltp-read-path-and-prepared-statements.md), [44](specs/phase-44-sql-expressions-and-pagination.md)–[47](specs/phase-47-ctes-and-subqueries.md) |
| `S2` | SQL Frontend | `sqllogictest` corpus & SQLite/model differentials | `S1` | **Done** | [48](specs/phase-48-sqllogictest-and-differentials.md) |
| `E1` | Event Analytics | `bitmapist`-style event/cohort crate & HTTP server | — | **Done** | [49](specs/phase-49-event-and-cohort-analytics.md), [50](specs/phase-50-event-store-chunk-persistence.md), [51](specs/phase-51-bytes-and-event-lru.md) |
| `N1` | Facade & Server | Public embedding facade crate (`rizzdb`) | — | **Partial** | [35](specs/phase-35-facade-and-pgwire-server.md), [36](specs/phase-36-oltp-read-path-and-prepared-statements.md), [37](specs/phase-37-projected-pk-reads-and-embedded-wal.md) |
| `N2` | Facade & Server | Standalone server & PostgreSQL wire protocol | `S1`, `N1` | **Partial** | [35](specs/phase-35-facade-and-pgwire-server.md) |
| `B1` | Benchmarks | Standing comparison table (PG, SQLite, DuckDB) | — | **Partial** | [41](specs/phase-41-embedded-oltp-benchmark.md) |
| `B2` | Benchmarks | Query/scale benchmarks & build tuning (`lto = "thin"`) | `Q3` | **Planned** | — |
| `R1` | Robustness | Resource bounds, memory/fd caps & backpressure | — | **Planned** | — |
| `R2` | Robustness | Verification gaps (crash loops, fuzzing, loom, faults) | — | **Planned** | — |
| `P1` | Scaling | Single-node partitions & partition pruning | — | **Planned** | — |
| `P2` | Scaling | Primary-follower replication | `P1` | **Planned** | — |
| `X1` | Extensions | Future index families (JSON-path, FTS, vector, geo) | — | **Planned** | — |
| `X2` | Extensions | Extension framework & serializable isolation / savepoints | — | **Planned** | — |

---

## 1. Query Engine

- **`Q1` — Logical plan, rewrites & cost-based access paths**
  - *Done:* Typed `LogicalPlan` IR, 3-valued logic optimizer, cost-based access-path selection
    (amending [ADR 0032](adr/0032-filtered-facet-counts-and-bitmap-selection.md)), and light-query
    PK fast path.
- **`Q2` — Streaming physical operators & batch representation**
  - *Done:* Pull-based streaming operators (`FilterProjectOp`, `TopKOp`, `SortOp`), typed
    `MIN`/`MAX` kernels, stripped residual filters for `RowPoint` / `OrderedIndex`.
  - *Remaining:* RLE/DICT encoded filters; batch validity representation (`Vec<bool>` vs. packed
    bitmaps, ADR 0009) and Arrow boundary decision; parallel (morsel/partitioned) execution
    (P3 close showed a 4.7–9.8× gap to 4-thread DuckDB on 10 M analytics vs. 2.3–2.7× at 1 thread).
- **`Q3` — Hash join & join planning**
  - *Done:* Memory-bounded `Inner`/`Left`/`Semi`/`Anti` hash joins, cardinality-based build-side
    choice, general `LogicalPlan` executor, nested-loop differential oracle.
  - *Remaining:* Multi-way join reordering, optional spill-to-disk above memory budget, DuckDB
    join differentials.
- **`Q4` — Read path & OLTP point/range tuning**
  - *Done:* O(1) intrusive `BlockCache` + 16-shard MVCC `RowCache`, zero-alloc memtable/key-log
    point & bounded-range cursors, `[min_key, max_key]` bulk-load PK uniqueness short-circuits,
    and direct-to-`ResultBatch` `PreparedSql` PK point/range fast paths (in-txn point read p50
    0.6 µs, prepared SQL point read 1.5 µs — 1.58× faster than SQLite; async mixed OLTP 7.2×
    faster than SQLite; bulk load 134–184k rows/s).
  - *Remaining:* Closing the ~54 µs vs. ~18 µs 100-row range-scan gap vs. SQLite (e.g. sorted PK
    cache); descending ordered-index scan with `LIMIT`; point-read memtable bound on large
    memtables.

---

## 2. SQL Frontend

- **`S1` — Core SQL parser, binder, executor & DDL/DML**
  - *Done:* Zero-dependency SQL parser/binder/executor covering full CRUD, DDL (`CREATE`/`DROP`/
    `ALTER TABLE`, `TRUNCATE`, `CREATE`/`DROP INDEX`), `DataType::Bytes` (`BLOB`/`BYTEA`),
    `PreparedSql` (`$1, ...`), `WITH` CTEs, derived tables, `[NOT] IN`/`[NOT] EXISTS`/scalar
    subqueries, joins, `GROUP BY`/`HAVING`, `ORDER BY`, `DISTINCT`, `LIMIT`/`OFFSET`, `CASE WHEN`,
    arithmetic, and scalar functions (`COALESCE`/`NULLIF`/`ABS`/`LOWER`/`UPPER`/`LENGTH`/`TRIM`/
    `SUBSTR`).
- **`S2` — SQL verification corpus**
  - *Done:* Zero-dependency `sqllogictest` (`.slt`) runner + 4 corpus files across `Reference`,
    `Lsm`, and `Column`; seeded randomized SQL differential against `rizzdb-model`; 31-query
    cross-engine differential against SQLite 3.

---

## 3. Event & Cohort Analytics (`bitmapist`-style)

- **`E1` — Event & cohort analytics**
  - *Done:* Core primitives (`DataType::Bytes` across WAL/LSM/SQL/pgwire; full roaring set-algebra
    and chunk serialization on `PBitmap`) plus isolated experimental crate `crates/rizzdb-events`
    (re-exported as `rizzdb::events`) with `EventStore`, raw binary roaring-chunk persistence,
    hot/cold LRU eviction + O(1) `open_lazy` PK-prefix loading, `Durability::Sync`/`Async` +
    `flush()`, `TimeBucket` helpers, `EventExpr` algebra, `CohortTable` retention matrices,
    zero-dep HTTP/1.1 keep-alive JSON server (`EventHttpServer` + `rizzdb-events-server` CLI), and
    `rizzdb-experiment events-cohort` benchmark (embedded: 272k/791k marks/s Sync/Async, 0.29 ms
    reopen, 751 µs 12×8 cohort; HTTP/1.1 TCP: 219k/483k marks/s, 1.27 ms 12×8 cohort — 2.7–5.7×
    faster on batch writes and 3.3× faster on cohorts than `todoist/bitmapist-server`).

---

## 4. Embedding Facade, Server & Network Protocol

- **`N1` — Public embedding facade crate (`rizzdb`)**
  - *Done:* Top-level `crates/rizzdb` hiding internal crates, exposing `Database`, `DatabaseConfig`
    (including `embedded()`), `Connection`, `PreparedStatement`, typed `RowRef` accessors
    (including `get_bytes`), `events` / `events_lazy`, online `backup`, `settle`, and `close`.
  - *Remaining:* Per-table storage choice on `CREATE TABLE`; expose `Session::read_at` and
    `Session::sync` on the facade; unified metrics/observability surface.
- **`N2` — Standalone server & PostgreSQL wire protocol**
  - *Done:* Zero-dependency PostgreSQL v3.0 TCP server (`rizzdb::server`, `rizzdb-server` CLI)
    with Simple Query (`'Q'`), transactions, `SET`/`SHOW`, SQLSTATE errors, disconnect cleanup,
    and graceful shutdown.
  - *Remaining:* Extended Query Protocol (`Parse`/`Bind`/`Execute`/`Describe`) for
    `psycopg`/`sqlx`/`tokio-postgres`; authentication & TLS; online backup command; connection /
    idle-transaction timeouts; metrics endpoint.

---

## 5. Engine Robustness, Resource Bounds & Verification

Carried from post-P2 review triage ([review-triage.md](review-triage.md)):

- **`R1` — Resource bounds, memory/fd caps & backpressure**
  - LSM open-fd bound (fd cache or coalescing small runs; 50 M load currently needs raised
    `ulimit -n`).
  - Index-attach catch-up bound by work/time rather than rounds under write saturation.
  - WAL tail trim on backup export (trim sealed segments instead of exporting full 4 MiB).
  - Memory & format caps: 64 MiB manifest snapshot limit, bitmap value-code reclamation/cap,
    per-row-group byte bound, conflict-table / index-root / key-log accounting under
    `memory_budget`, streaming WAL replay.
  - Backpressure & durability polish: slowdown stage before `WriteStalled`, durable failure state
    for failed ordered-index builds, long-snapshot GC/dirty-set handling.
- **`R2` — Verification gaps**
  - Multi-writer crash loops (group commit with concurrent writers) and black-box concurrency
    history checker.
  - Fuzzing of WAL, manifest and run decoders; Miri / sanitizer runs.
  - Additional loom models (backup vs. cleanup/close, block cache, real index build, registry
    races).
  - Stronger `SimVfs` fault injection (bit rot on synced data, persistent `ENOSPC`, errors on
    create/rename/read); self-maintaining crash-loop seeds.

---

## 6. Benchmarks, Comparisons & Build Tuning

- **`B1` — Standing comparison table**
  - *Done:* Repeatable embedded OLTP benchmark (`rizzdb-experiment oltp-embedded`) and native
    `libsqlite3` comparison runner (`scripts/bench/oltp-compare-sqlite.py`).
  - *Remaining:* Full GCE standing comparison table ([comparison-table.md](experiments/comparison-table.md))
    driver for PostgreSQL (4-thread OLTP), SQLite (1 M rows) and DuckDB (10 M analytics), and the
    first dated GCE host column.
- **`B2` — Query/scale benchmarks & build tuning**
  - Add e-shop join queries, DataFusion comparison, and orders-shaped larger-than-memory run
    (replacing P2 criterion 7's proxy).
  - Evaluate `lto = "thin"` on the measurement host; compare row-primary vs. column-primary on
    the same workload, single-commit-section scaling, and column-primary key-tree overhead
    (~43 B/row).

---

## 7. Scaling: Partitions & Replication

- **`P1` — Single-node partitions**
  - Partition IDs in the public API, partitioned tables, partition pruning in the planner,
    per-partition maintenance.
- **`P2` — Primary-follower replication**
  - Follower seeded from online backup, applying leader WAL with bounded lag, consistent snapshot
    reads on followers, leader/follower crash loops; revisit Quint/TLA+ for the protocol.
  - Later / exploratory: sharding, replicated logs, object storage, distributed transactions.

---

## 8. Future Index Families & Extensions

- **`X1` — Future index families**
  - JSON-path, full-text inverted, vector (ANN) with exact MVCC visibility, geospatial.
- **`X2` — Extension framework & isolation**
  - Versioned, capability-checked extension functions, types and index implementations.
  - Serializable isolation / predicate conflicts, savepoints (when SQL needs them).

---

## Measurement Host & Cloud Budget

- **Host:** GCE `c3-standard-4-lssd` Spot (4 vCPU, 16 GB, local NVMe, `pd-balanced`) via the
  bench gateway ([bench-gcp.md](bench-gcp.md)), one VM at a time. Larger machines require
  explicit user approval.
- **Standing spend limits** (decision-log row 65): ≤ ≈ $5 per launch, stop and ask before
  passing 75 % of an active budget window (≈ $15 for the next wave of work).
