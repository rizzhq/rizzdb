# RizzDB Roadmap

- **Status:** Living backlog (created 2026-11-30). Replaces the fixed P4/P5 milestone plans
  ([archive/p4-plan.md](archive/p4-plan.md) is kept as historical context).
- **Issues:** this file is the issue tracker. An issue is one deliverable with a checkable goal,
  identified by `#N` (the next free number; never reused). Until 2026-12-03 work was also
  numbered by phase (Phases 0–71, specs in [archive/phases/](archive/phases/)); a phase number
  is now history only.
- **Workflow** ([development-process.md](development-process.md#issue-workflow)):
  1. **Pick:** mark the issue `In progress` in the **Status overview** table below; if it
     changes behaviour or public API, create `docs/specs/issue-N-<slug>.md`
     ([template](templates/issue-spec.md)).
  2. **Close:** close the spec with its `## Outcome`, mark the issue `Done` (priority `—`) with
     its spec link, and file each follow-up as a new issue (`Planned`) with its own priority.
     Update `README.md` if architecture or public capabilities changed.

## Status overview

Single source of truth for priority, status, and spec links.
Priorities: `P1` (next up) · `P2` (next wave) · `P3` (long-term) · `—` (`Done`).
Statuses: `Planned` · `In progress` · `Done`.

| Issue | Priority | Area | Topic | Depends on | Status | Specs (phases up to #44) |
| --- | --- | --- | --- | --- | --- | --- |
| `#11` | **P1** | Facade & Server | pgwire Extended Query Protocol, auth/TLS & timeouts | `#9` | **Planned** | — |
| `#45` | **P1** | Query Engine | The demo's block cache share: a bulk read's chunks evicted by other requests | `#44` | **Planned** | — |
| `#46` | **P1** | Robustness | Demo cold start: 4–5 s open, once in 40 starts 16.6 s | — | **Planned** | — |
| `#47` | **P1** | Query Engine | A streamed scan of a small row table through the block cache | — | **Planned** | — |
| `#48` | **P1** | Query Engine | `facet_rows` by an ordered index for a set whose rows lie late in the order | `#40` | **Planned** | — |
| `#49` | **P1** | Query Engine | Facet counts of a narrow range within a category | `#35` | **Planned** | — |
| `#50` | **P1** | Query Engine | Order and limit pushed into a grouped aggregate | — | **Planned** | — |
| `#43` | **P1** | Robustness | Format & memory caps | `#39` | **Planned** | — |
| `#51` | **P1** | Robustness | Backpressure & durability polish | `#39` | **Planned** | — |
| `#13` | **P1** | Benchmarks | GCE standing comparison table (PG, SQLite, DuckDB) | `#10` | **Planned** | — |
| `#29` | **P2** | Query Engine | PK-clustered range-scan cache & large-memtable point-read bound | `#4`, `#14` | **Planned** | — |
| `#28` | **P2** | Facade & Server | `Session::read_at`/`sync` & unified metrics surface | `#8`, `#15` | **Planned** | — |
| `#16` | **P2** | Query Engine | Parallel (morsel) execution, packed validity & RLE/DICT filters | `#2` | **Planned** | — |
| `#17` | **P2** | Robustness | Verification gaps (crash loops, fuzzing, loom, faults) | — | **Planned** | — |
| `#18` | **P2** | Benchmarks | Query/scale benchmarks & build tuning (`lto = "thin"`) | `#3` | **Planned** | — |
| `#19` | **P3** | Query Engine | Multi-way join reordering & spill-to-disk joins | `#3` | **Planned** | — |
| `#20` | **P3** | Scaling | Single-node partitions & partition pruning | — | **Planned** | — |
| `#21` | **P3** | Scaling | Primary-follower replication | `#20` | **Planned** | — |
| `#22` | **P3** | Extensions | Future index families (JSON-path, vector, geo) | — | **Planned** | — |
| `#23` | **P3** | Extensions | Extension framework & serializable isolation / savepoints | — | **Planned** | — |
| `#1` | — | Query Engine | Logical plan, rewrites & cost-based access paths | — | **Done** | [31](archive/phases/phase-31-logical-plan-and-cost-model.md) |
| `#2` | — | Query Engine | Pull-based streaming physical operators & typed kernels | `#1` | **Done** | [32](archive/phases/phase-32-streaming-operators.md) |
| `#3` | — | Query Engine | Memory-bounded hash joins & `execute_logical` | `#2` | **Done** | [33](archive/phases/phase-33-hash-join-and-logical-exec.md) |
| `#4` | — | Query Engine | Point-read, MVCC `RowCache` & bulk-load fast paths | — | **Done** | [36](archive/phases/phase-36-oltp-read-path-and-prepared-statements.md)–[40](archive/phases/phase-40-reader-range-scan-and-batched-cache.md), [42](archive/phases/phase-42-zero-alloc-pk-reads-and-direct-batch.md), [43](archive/phases/phase-43-bulk-load-pk-uniqueness-fast-path.md) |
| `#5` | — | SQL Frontend | Core SQL parser, binder, executor & DDL/DML | `#1`, `#3` | **Done** | [34](archive/phases/phase-34-sql-frontend.md), [36](archive/phases/phase-36-oltp-read-path-and-prepared-statements.md), [44](archive/phases/phase-44-sql-expressions-and-pagination.md)–[47](archive/phases/phase-47-ctes-and-subqueries.md) |
| `#6` | — | SQL Frontend | `sqllogictest` corpus & SQLite/model differentials | `#5` | **Done** | [48](archive/phases/phase-48-sqllogictest-and-differentials.md) |
| `#7` | — | Event Analytics | `bitmapist`-style event/cohort crate & HTTP server | — | **Done** | [49](archive/phases/phase-49-event-and-cohort-analytics.md), [50](archive/phases/phase-50-event-store-chunk-persistence.md), [51](archive/phases/phase-51-bytes-and-event-lru.md) |
| `#8` | — | Facade & Server | Public embedding facade crate (`rizzdb`) | — | **Done** | [35](archive/phases/phase-35-facade-and-pgwire-server.md), [36](archive/phases/phase-36-oltp-read-path-and-prepared-statements.md), [37](archive/phases/phase-37-projected-pk-reads-and-embedded-wal.md) |
| `#9` | — | Facade & Server | Standalone pgwire TCP server (Simple Query) | `#5`, `#8` | **Done** | [35](archive/phases/phase-35-facade-and-pgwire-server.md) |
| `#10` | — | Benchmarks | Embedded OLTP benchmark & SQLite comparison runner | — | **Done** | [41](archive/phases/phase-41-embedded-oltp-benchmark.md) |
| `#24` | — | Demo & Dogfooding | Demo E-shop (seed data, HTTP API, UI & Cloud Run deploy) | `#5`, `#7`, `#8` | **Done** | [52](archive/phases/phase-52-demo-eshop.md) |
| `#25` | — | Demo & Dogfooding | Demo live on Cloud Run with CD from GitHub Actions | `#24` | **Done** | [deploy-demo-shop.md](deploy-demo-shop.md) |
| `#26` | — | Demo & Dogfooding | Demo E-shop Super-UX: search/typeahead & disjunctive per-category faceting | `#24` | **Done** | [53](archive/phases/phase-53-demo-eshop-super-ux.md) |
| `#15` | — | Facade & Server | Per-table storage DDL (`WITH (storage = 'column' \| 'row')`) | `#8` | **Done** | [54](archive/phases/phase-54-per-table-storage-ddl.md) |
| `#14` | — | Query Engine | Descending `OrderedIndex` `LIMIT` & unfiltered `ORDER BY ... LIMIT` pushdown | `#4` | **Done** | [55](archive/phases/phase-55-descending-ordered-limit.md) |
| `#27` | — | Query & Index | Native inverted roaring-bitmap Full-Text Search index (`FtsIndex`, BM25, typo & facet integration) | `#2`, `#5` | **Done** | [56](archive/phases/phase-56-full-text-search-index.md) |
| `#12` | — | Robustness | Strict memory/row-cache caps, checkpoint/index-wait API & 1M products in 512 MiB RAM | `#15`, `#14`, `#27` | **Done** | [57](archive/phases/phase-57-1m-products-512mb.md) |
| `#30` | — | Query & Index | Engine-managed persistent `FULLTEXT` index (`CREATE FULLTEXT INDEX`, `.fts` persistence & `Database::fts_search`) | `#27` | **Done** | [58](archive/phases/phase-58-persistent-fulltext-index.md) |
| `#32` | — | Query Engine | An unbounded ordered-index prefix competes on cost (bitmap / full scan) | `#1` | **Done** | [59](archive/phases/phase-59-unbounded-ordered-prefix-cost.md) |
| `#33` | — | Query Engine | Key-lookup join for a small side (primary-key point reads instead of a table scan) | `#3` | **Done** | [60](archive/phases/phase-60-key-lookup-join-for-small-sides.md) |
| `#36` | — | Query Engine | Projected ordered-index reads and storage range estimates in the cost model | `#32` | **Done** | [61](archive/phases/phase-61-projected-ordered-reads-and-range-costs.md) |
| `#34` | — | Robustness | Streamed join probe side under an aggregate | `#33` | **Done** | [62](archive/phases/phase-62-streamed-join-probe-side.md) |
| `#37` | — | Robustness | Query memory pool: what read queries keep, shared limit, demo back on 512 MiB | `#34` | **Done** | [64](archive/phases/phase-64-query-memory-pool.md) |
| `#38` | — | Query & Index | Full-text matches in facet queries and listings, plural stemming | `#30` | **Done** | [63](archive/phases/phase-63-full-text-facets-and-stemming.md) |
| `#31` | — | Robustness | LSM open-fd cap & WAL backup trim | `#12` | **Done** | [65](archive/phases/phase-65-open-run-files-and-wal-trim.md) |
| `#35` | — | Query & Index | Range facets from ordered indexes & dense counts for a small `E` | — | **Done** | [66](archive/phases/phase-66-range-facets-from-ordered-indexes.md) |
| `#41` | — | Observability | Per-query profile: counters and exclusive phase times, span detail for slow queries, `EXPLAIN ANALYZE` | — | **Done** | [67](archive/phases/phase-67-query-profile.md) |
| `#40` | — | Query Engine | Demo latencies from the query profile: `facet_rows` pages from the row set, wide ranges from the column, two-step ordered pages, typed sparse aggregation | `#35`, `#41` | **Done** | [68](archive/phases/phase-68-demo-latencies.md) |
| `#39` | — | Robustness | Index-attach catch-up bounded by work and time, committers slowed while it is behind | `#31` | **Done** | [69](archive/phases/phase-69-catch-up-bound.md) |
| `#42` | — | Query Engine | A column chunk checked in one pass at the cache insert: bulk reads by a bitmap and first reads after a start | `#40` | **Done** | [70](archive/phases/phase-70-one-pass-chunk-check.md) |
| `#44` | — | Query Engine | A bulk fetch reads a group's missing chunks in one file read | `#42` | **Done** | [71](archive/phases/phase-71-coalesced-chunk-reads.md) |

---

## Active backlog

### P1 — Next up

- **`#11` — pgwire Extended Query Protocol, auth/TLS & timeouts**
  - Extended Query Protocol (`Parse`/`Bind`/`Execute`/`Describe`) and server-side prepared
    statements for `psycopg`/`sqlx`/`tokio-postgres`; authentication & TLS; online backup command
    over the server; connection and idle-transaction timeouts; metrics endpoint.
- **`#45` — The demo's block cache share** *(split from `#44`, 2026-12-03)*
  - The demo's block cache (16 MiB) does not hold a bulk read's chunks beside the other
    requests' ("Laptops by CPU/RAM" after other requests: 6,496 of 9,903 chunks missed,
    231 ms against 125–152 ms repeated); decide its share of the memory budget.
- **`#46` — Demo cold start** *(split from `#44`, 2026-12-03)*
  - The database opens in 4–5 s, once in 40 starts in 16.6 s (cause unknown; not changed by
    Phases 67–69).
- **`#47` — A streamed scan of a small row table through the block cache** *(split from `#44`,
  2026-12-03)*
  - A streamed scan of a row table (`Txn::rows_columns`) does not fill the block cache and
    re-reads and re-decodes its blocks every time: the demo's `order_items` (125k rows) takes
    ~75 ms streamed against ~26 ms collected through the cache; the analytics request's scans
    are now most of its time. Decide what a streamed scan of a small table may cache.
- **`#48` — `facet_rows` for a late set** *(split from `#44`, 2026-12-03)*
  - `facet_rows` by an ordered index abandons the walk when the set's rows lie late in the
    order ("headphones" by price descending: 25k entries walked, then the sort column of
    170k rows, ~27 ms against ~5 ms ascending). Start the walk at the set's extreme key (zone
    maps, or the bitmap of a banded position).
- **`#49` — Facet counts of a narrow range** *(split from `#44`, 2026-12-03)*
  - The facet counts of a narrow price range within a category (2,391 rows) take 32 ms; profile
    the range conjunct's ordered read.
- **`#50` — Order and limit pushed into a grouped aggregate** *(split from `#44`, 2026-12-03)*
  - A grouped aggregate under `Sort` + `Limit` nodes (a CTE) builds every group's output row
    (100k groups, ~50 ms) before ten are kept: push the order and limit into the aggregate.
- **`#43` — Format & memory caps** *(split from `#39`, 2026-12-03)*
  - 64 MiB manifest snapshot limit, bitmap value-code reclamation/cap, per-row-group byte bound,
    conflict-table / index-root / key-log accounting under `memory_budget`, streaming WAL
    replay.
- **`#51` — Backpressure & durability polish** *(split from `#43`, 2026-12-03)*
  - Slowdown stage before `WriteStalled`, durable failure state for failed ordered-index builds,
    long-snapshot GC/dirty-set handling.
- **`#13` — GCE standing comparison table (PG, SQLite, DuckDB)**
  - Full GCE standing comparison table ([comparison-table.md](experiments/comparison-table.md))
    driver for PostgreSQL (4-thread OLTP), SQLite (1 M rows) and DuckDB (10 M analytics), and the
    first dated GCE host column.

### P2 — Next wave

- **`#29` — PK-clustered range-scan cache & large-memtable point-read bound** *(split from `#14`)*
  - Close the remaining ~54 µs vs. ~18 µs 100-row range-scan gap vs. SQLite (e.g. PK-clustered
    sorted cache); point-read memtable bound on large memtables.
- **`#28` — `Session::read_at`/`sync` & unified metrics surface** *(split from `#15`)*
  - Expose `Session::read_at` and `Session::sync` on `rizzdb`; unified metrics and observability
    surface.
- **`#16` — Parallel (morsel) execution, packed validity & RLE/DICT filters**
  - Single-threaded vs. parallel (morsel/partitioned) execution (closing the 4-thread DuckDB gap
    on 10 M analytics); batch validity representation (`Vec<bool>` vs. packed bitmaps, ADR 0009)
    and Arrow boundary decision; RLE/DICT encoded filters where workloads benefit.
- **`#17` — Verification gaps**
  - Multi-writer crash loops (group commit with concurrent writers) and black-box concurrency
    history checker.
  - Fuzzing of WAL, manifest and run decoders; Miri / sanitizer runs.
  - Additional loom models (backup vs. cleanup/close, block cache, real index build, registry
    races).
  - Stronger `SimVfs` fault injection (bit rot on synced data, persistent `ENOSPC`, errors on
    create/rename/read); self-maintaining crash-loop seeds.
- **`#18` — Query/scale benchmarks & build tuning**
  - Add e-shop join queries, DataFusion comparison, and orders-shaped larger-than-memory run
    (replacing P2 criterion 7's proxy).
  - Evaluate `lto = "thin"` on the measurement host; compare row-primary vs. column-primary on
    the same workload, single-commit-section scaling, and column-primary key-tree overhead
    (~43 B/row).

### P3 — Long-term

- **`#19` — Multi-way join reordering & spill-to-disk joins**
  - Multi-way join reordering, optional spill-to-disk above memory budget, DuckDB join
    differentials.
- **`#20` — Single-node partitions**
  - Partition IDs in the public API, partitioned tables, partition pruning in the planner,
    per-partition maintenance.
- **`#21` — Primary-follower replication**
  - Follower seeded from online backup, applying leader WAL with bounded lag, consistent snapshot
    reads on followers, leader/follower crash loops; revisit Quint/TLA+ for the protocol.
  - Later / exploratory: sharding, replicated logs, object storage, distributed transactions.
- **`#22` — Future index families**
  - JSON-path, vector (ANN) with exact MVCC visibility, geospatial.
- **`#23` — Extension framework & isolation**
  - Versioned, capability-checked extension functions, types and index implementations.
  - Serializable isolation / predicate conflicts, savepoints (when SQL needs them).

---

## Completed

- **`#1`:** Typed `LogicalPlan` IR, 3VL optimizer, cost-based access-path selection (amending
  [ADR 0032](adr/0032-filtered-facet-counts-and-bitmap-selection.md)), light-query PK fast path.
- **`#2`:** Pull-based streaming operators (`FilterProjectOp`, `TopKOp`, `SortOp`), typed
  `MIN`/`MAX` kernels, stripped residual filters for `RowPoint` / `OrderedIndex`.
- **`#3`:** Memory-bounded `Inner`/`Left`/`Semi`/`Anti` hash joins, cardinality-based build-side
  choice, `execute_logical`, nested-loop differential oracle.
- **`#4`:** O(1) intrusive `BlockCache` + 16-shard MVCC `RowCache`, zero-alloc memtable/key-log
  point & bounded-range cursors, `[min_key, max_key]` bulk-load PK uniqueness short-circuits,
  direct-to-`ResultBatch` `PreparedSql` PK fast paths (in-txn point read 0.6 µs; prepared SQL
  point read 1.5 µs — 1.58× faster than SQLite; async mixed OLTP 7.2× faster than SQLite; bulk
  load 134–184k rows/s).
- **`#5`:** Zero-dependency SQL parser/binder/executor covering CRUD, DDL (`CREATE`/`DROP`/
  `ALTER TABLE`, `TRUNCATE`, `CREATE`/`DROP INDEX`), `DataType::Bytes` (`BLOB`/`BYTEA`),
  `PreparedSql` (`$1, ...`), `WITH` CTEs, derived tables, `[NOT] IN`/`[NOT] EXISTS`/scalar
  subqueries, joins, `GROUP BY`/`HAVING`, `ORDER BY`, `DISTINCT`, `LIMIT`/`OFFSET`, `CASE WHEN`,
  arithmetic, and scalar functions.
- **`#6`:** Zero-dependency `sqllogictest` (`.slt`) runner + 4 corpus files across `Reference`,
  `Lsm`, and `Column`; seeded randomized SQL differential against `rizzdb-model`; 31-query
  cross-engine differential against SQLite 3.
- **`#7`:** Core primitives (`DataType::Bytes` across WAL/LSM/SQL/pgwire; full roaring set-algebra
  and chunk serialization on `PBitmap`) plus isolated crate `crates/rizzdb-events` (re-exported as
  `rizzdb::events`) with raw binary roaring-chunk persistence, hot/cold LRU + O(1) `open_lazy`,
  `Durability::Sync`/`Async` + `flush()`, `TimeBucket`, `EventExpr`, `CohortTable`, HTTP/1.1
  keep-alive JSON server (`EventHttpServer` + `rizzdb-events-server`), and `events-cohort`
  benchmark (embedded: 272k/791k marks/s, 0.29 ms reopen, 751 µs 12×8 cohort; HTTP/1.1 TCP:
  219k/483k marks/s, 1.27 ms 12×8 cohort — 2.7–5.7× faster batch writes and 3.3× faster cohorts
  than `todoist/bitmapist-server`).
- **`#8`:** Top-level `crates/rizzdb` hiding internal crates, exposing `Database`, `DatabaseConfig`
  (`embedded()`), `Connection`, `PreparedStatement`, typed `RowRef` accessors (`get_bytes`),
  `events` / `events_lazy`, online `backup`, `settle`, and `close`.
- **`#9`:** Zero-dependency PostgreSQL v3.0 TCP server (`rizzdb::server`, `rizzdb-server` CLI)
  with Simple Query (`'Q'`), transactions, `SET`/`SHOW`, SQLSTATE errors, disconnect cleanup, and
  graceful shutdown.
- **`#10`:** Repeatable embedded OLTP benchmark (`rizzdb-experiment oltp-embedded`) and native
  `libsqlite3` comparison runner (`scripts/bench/oltp-compare-sqlite.py`).
- **`#24`:** Self-contained Demo E-shop (`crates/rizzdb-demo-shop`) over embedded `rizzdb` +
  `rizzdb-events` with deterministic seeder (`10k` products, `40k` orders, `100k` items, `86.5k`
  events; `16 MiB` on disk), faceted storefront, ACID checkout, SQL OLAP + roaring funnel/cohort
  dashboard, read-only SQL playground, live SQL/Latency Inspector, and pre-seeded scale-to-zero
  Cloud Run `Dockerfile` + [deploy-demo-shop.md](deploy-demo-shop.md).
- **`#32`:** An ordered index whose equality prefix alone bounds no work no longer wins by rule:
  the cost model compares it with the bitmap scan and the full scan when the bitmap can estimate
  its rows (`COUNT(*)` over a 19 % category: 3.7 s → 5 ms on 1M products).
- **`#33`:** A join of a small side (at most 1024 rows) with a table on its one-column primary key
  reads that table by key instead of scanning it (analytics top-10 products: +169 → +10–37 MiB).
- **`#36`:** Ordered-index reads fetch only the needed columns (projected `multi_get`), and a range
  without an `ORDER BY ... LIMIT` pushdown competes on cost with a storage estimate of its entries
  (run block index): `COUNT(*)` over a range of 190k of 1M rows 3.6 s → 18 ms.
- **`#34`:** An aggregate over a join streams its probe side (a table scan) batch by batch into
  the aggregate instead of materializing the join: "Category Price Stats" over 1M products +61 →
  +0 MiB, four at once +109 → +1 MiB.
- **`#38`:** A facet query can be restricted to a full-text match (`FacetQuery::matching`; the
  match set is part of the bitmap request), and `facet_rows` lists its rows sorted, paged or by
  BM25; the full-text index stems plurals. The demo's search is exact (total, facets, every
  page) instead of a 400-row sample, and finds categories through a `tags` column.
- **`#37`:** Read queries charge what they keep (scan batches held whole, sort input, output,
  aggregate groups, join results) to a pool shared by concurrent queries
  (`DatabaseConfig::query_memory_limit`); past it a query fails instead of growing the process.
  The demo drops its one-heavy-query gate and runs on 512 MiB again (26 concurrent heavy queries
  peak at ~470 MiB with tuned malloc).
- **`#31`:** An engine keeps at most `LsmConfig::max_open_runs` (512) run files open, least
  recently used closed and reopened on a read ([ADR 0043](adr/0043-bounded-open-run-files.md));
  an online backup exports sealed WAL segments without their preallocated zeros.
- **`#35`:** A facet range conjunct an ordered index answers becomes a row set (or the rows
  outside it, `FacetRequest::rows_not`), so the request stays on bitmaps; sparse chunks of `E`
  are counted against a dense bitset. Demo range facets 1.7 s → 46 ms (`Scan`) and 240 ms →
  73 ms (`Fetch`) locally, a category and brand 82 → 36 ms.
- **`#41`:** A query reports what it read and where its time went (`rizzdb::profile::capture`:
  counters and exclusive phase times, thread-local, a load and a branch when off); `EXPLAIN
  ANALYZE` prints the plans that ran with the profile; the demo shows it in its engine log and
  playground and exports it on each operation's span (child spans per phase from 50 ms).
- **`#40`:** `facet_rows` pages from the query's row set without reading the matching rows (BM25
  within it, the sort column's bitmap values, an ordered index walked within it, or the rows'
  sort column alone); a wide facet range of a column table is read from the column; an ordered
  page under a filter reads whole rows only for the entries that pass; one integer `GROUP BY`
  key of any span folds typed. Demo, locally (warm medians): a sorted search page 37 → 6 ms, a wide
  range's facets 138–175 → 43–50 ms, an ordered page under a price range 34 → 3 ms, "top 10
  products" 238 → 113 ms.
- **`#42`:** A column chunk entering the block cache from a point read is checked in one
  decode instead of two, and a DICT Text chunk without building its values: the first read of
  many rows by a bitmap 633 → 128 ms locally, first sorted pages after a start about half.
- **`#44`:** A bulk fetch by a bitmap reads a group's missing column chunks in one file read
  (at most 64 KiB) instead of one read each: "Laptops by CPU/RAM" on the deployed demo first
  after a start 614 → 435 ms (9,903 → 3,301 reads), after other requests 382 → 231 ms.
- **`#39`:** A handover's catch-up applies what its build left queued, then runs with
  committers slowed (the priority gate held, up to 2 ms per commit) for at most
  `catch_up_slowdown` (200 ms) before the attach takes what is left: a handover step is
  bounded by work and time, and an index attaches under a load that outran the old rounds.
- **`#25`:** The demo runs on Cloud Run (`rizzdb-demo-shop`, `europe-west1`, project
  `jsedlacek-nexdb-bench`); the workflow `Deploy demo` builds, smoke-tests and deploys every commit
  of `main` that passed `CI` (Workload Identity Federation, no key in GitHub;
  [deploy-demo-shop.md](deploy-demo-shop.md#continuous-deployment-github-actions)).

---

## Measurement Host & Cloud Budget

- **Host:** GCE `c3-standard-4-lssd` Spot (4 vCPU, 16 GB, local NVMe, `pd-balanced`) via the
  bench gateway ([bench-gcp.md](bench-gcp.md)), one VM at a time. Larger machines require
  explicit user approval.
- **Standing spend limits** (decision-log row 65): ≤ ≈ $5 per launch, stop and ask before
  passing 75 % of an active budget window (≈ $15 for the next wave of work).
