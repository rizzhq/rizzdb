# Query Planning & Execution

## At a Glance

`rizzdb-exec` is RizzDB's single query planner and vectorized executor. It takes finalized `SlotId`
IR (`BoundStatement` / `TypedExpr`) from `rizzdb-sql`, transforms it through a **fixed 6-stage
optimizer**, and runs dependency-ordered **push pipelines** over byte-capped columnar `Batch`es
(`<= 8,192` rows or `256 KiB`).

Because access paths and inner-join order resolve **at execution time** using live table estimates,
bound parameter values, and `ANALYZE` JSONB path statistics, cached plans adapt automatically to
data growth and parameter selectivity without replanning. Every blocking operator (`Sort`,
`HashAggregate`, `HashJoin`, `Distinct`, `Window`, `CteSpool`) accounts memory explicitly through
`QueryCtx`/`Resources` and **spills cleanly to VFS files** under budget pressure.

```mermaid
flowchart LR
    ir["BoundStatement\n(SlotId IR)"] --> opt["6-Stage Optimizer\nValidate -> Inline/Decorrelate\n-> Pushdown -> Join Order\n-> Access Path -> Order/Limit"]
    opt --> pipe["Push Pipelines\nSource -> Stateless Transforms\n-> Sink (Flow::More / Done)"]
    pipe -- "blocking op\nrefuses try_grow" --> spill["VFS SpillFile\n(query-spill-*.tmp\nvia FilePool)"]
    pipe --> out["Streaming Output<'a>\n(ResultBatch <= 256 KiB)"]
```

### Core Invariants

1. **One planner, zero raw AST:** No `SqlExpr` or column names cross into `rizzdb-exec`; all
   operators consume `BoundStatement` with integer `SlotId`s.
2. **Zero thread-local execution state:** Every cancellation flag, memory reservation, deadline,
   timezone, enum lookup, and hash seed flows explicitly through `QueryCtx` and `&dyn Resources`
   (enforced by `xtask`).
3. **Byte-capped streaming end-to-end:** Batches cap at `min(8_192 rows, 256 KiB)` with RAII
   `Reservation`s; whole-range `Vec`/`Batch` storage reads are banned outside `rizzdb-txn` unless
   justified.
4. **Spill-or-fail under `QueryMemoryPool`:** Every blocking operator uses `Reservation::try_grow`
   (which never latches OOM) and falls back to CRC-32C VFS spill files (`SpillFile`, unlinked on
   `Drop`).
5. **Version-gated engine-scoped caches:** `PlanCache` and `WriteShapeCache` live inside
   `EngineInner::sql_caches` keyed by `(engine_id, BindEnvKey)` — zero process globals, bypassed
   during staged DDL.

### Code Map

| Crate / Path | Responsibility | Key Entry Points |
| --- | --- | --- |
| `rizzdb-core` | Columnar `Batch`/`Column`/`ColumnVec`, `Resources` trait, `JsonbPathStats` | [`batch.rs`](../../crates/rizzdb-core/src/batch.rs), [`ctx.rs`](../../crates/rizzdb-core/src/ctx.rs) |
| `rizzdb-txn` | Pull-based streaming storage cursors (`RowCursor`, `Batches<'a>`) | [`row_cursor.rs`](../../crates/rizzdb-txn/src/row_cursor.rs) |
| `rizzdb-lsm` | Bounded storage decode sinks (`BoundedDecodeSink`, `MAX_DECOMPRESSED_BYTES`) | [`decode_sink.rs`](../../crates/rizzdb-lsm/src/decode_sink.rs) |
| `rizzdb-exec` | Algebra, 6-stage optimizer, cost/access choice, vectorized eval, spill, `EXPLAIN` | [`access/choose.rs`](../../crates/rizzdb-exec/src/access/choose.rs), [`cost.rs`](../../crates/rizzdb-exec/src/cost.rs), [`expr.rs`](../../crates/rizzdb-exec/src/expr.rs), [`spill.rs`](../../crates/rizzdb-exec/src/spill.rs), [`cache.rs`](../../crates/rizzdb-exec/src/cache.rs), [`explain.rs`](../../crates/rizzdb-exec/src/explain.rs) |
| `rizzdb-query` | `Statement` account owner, `WriteShapeCache` | [`write_template.rs`](../../crates/rizzdb-query/src/sql/write_template.rs) |

*Related specs:* [sql-and-types.md](sql-and-types.md) · [memory-and-io.md](memory-and-io.md) ·
[storage-and-wal.md](storage-and-wal.md) · [indexes-and-segments.md](indexes-and-segments.md)

---

## 1. Columnar `Batch` Model & Byte-Capped Batching

Operators and storage exchange immutable columnar batches
([`rizzdb-core/src/batch.rs`](../../crates/rizzdb-core/src/batch.rs),
[ADR-0009](../adr/0009-own-batch-type-arrow-later.md)):

- **Scan vs. result batches:** Scan batches are
  `Batch { row_ids: Vec<RowId>, columns: Vec<Column> }` so MVCC rechecks
  ([ADR-0008](../adr/0008-bitmap-index-candidate-superset.md)) and delta merges work uniformly.
  Query outputs (`ResultBatch` / `ResultSet`) drop `row_ids`; rows materialize only at row-oriented
  API boundaries.
- **Logical `Column` over `ColumnVec`:** Each `Column` holds `data_type: DataType`,
  `data: ColumnVec`, and `validity: Vec<bool>` (NULL slots hold a physical default). `ColumnVec` has
  13 variants: `Int16`, `Int32`, `Int64`, `Int128`, `Interval`, `Float32`, `Float64`, `Bool`,
  `Text(Vec<Arc<str>>)`, `Json(Vec<Json>)`, `Dict(Dict)`, `Bytes(Vec<Arc<[u8]>>)`, and
  `Array(Vec<ArrayVal>)`. `Dict` carries `u32` codes into a shared sorted dictionary plus
  batch-local `extra` strings; `Column` equality is logical across `Text` and `Dict`.
- **Byte caps & wide-row protection
  ([ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)):** Execution batches
  cap at `8,192` rows or `256 KiB` (`OUT_BATCH_BYTES`, `ORDERED_BATCH_BYTES`,
  [`row_cursor::BATCH_BYTES`](../../crates/rizzdb-txn/src/row_cursor.rs)) with an attached RAII
  `Reservation` (a single oversized value emits a 1-row batch). Initial batches stay small before
  row width is observed (`FIRST_BATCH_ROWS = 4` in `RowCursor`, `64` in `BatchStream`). Storage
  row-tree chunks and columnar scan groups cap at ~`4 MiB` decoded (`stored_bytes * 8` estimate for
  FSST); row-scan text dictionaries materialize past `1 MiB`.

---

## 2. Unified Logical Algebra & 6-Stage Optimizer

`rizzdb-exec` exposes `prepare(bound) -> Option<Prepared>`,
`prepare_write(bound, writer) -> Option<PreparedWrite>`, and streaming `Output<'a>` of
`ResultBatch`es ([ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md),
[ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md)).

### Optimizer Pipeline

| Stage | What It Does |
| --- | --- |
| **1. Validation & simplification** | `check_outer_aggregates`, `check_grouping`, constant folding, boolean simplification, and lossless unwrapping (`access::unwrap_lossless_column`, `DataType::is_lossless_order_preserving_cast`, `DataType::coerce_cmp_for_target`, `DataType::bind_param_value`) to fold impossible bounds to `Read::Nothing` while guarding `Float32`/`Float64` and TZ-dependent `TIMESTAMPTZ` casts |
| **2. CTEs, flattening & decorrelation** | Bounded CTE inlining (`inline_ctes`), bound-IR derived-table flattening (`flatten_derived`), and `decorrelate` (rewriting correlated `WHERE [NOT] EXISTS`/`IN` into semi/anti joins) |
| **3. Predicate/limit pushdown & pruning** | Extracts column/expr comparisons, `IN`, `LIKE`, keyset `OR`, and JSON path predicates into `TableSource::facts` and `ScanFilters`, pruning unread columns and pushing shredded `JsonPathProj` gathers to storage |
| **4. Execution-time join ordering** | `JoinPlan::order` orders inner-join chains greedily from live estimates, index/bitmap selectivity, and JSONB `ndistinct` (outer joins preserve SQL order); picks `LookupJoin` when one side is `<= 1,024` rows and the other is keyed, else hash join; PK-joined `ORDER BY ... LIMIT` reads in ordered windows |
| **5. Execution-time access path** | [`access/choose.rs`](../../crates/rizzdb-exec/src/access/choose.rs) + [`cost.rs`](../../crates/rizzdb-exec/src/cost.rs) (`estimate_ordered_vs_scan`, `estimate_bitmap_vs_scan`) choose `Read::{Nothing, Points, Index, Bitmap, Rows, Stop, Full}` plus specialized pushdowns (`IndexExtremes`, `BitmapFacetAggregate`, `JsonBitmapFacetAggregate`, `BitmapLiveCount`, `BandedBitmapCount`, `FtsIndexScan`, `PreAggJoin`) |
| **6. Order & limit enforcement** | Elides `Sort` when the access path already delivers required order, fuses `Sort + Limit` into bounded top-K, and strips redundant `Filter` when `Storage::scan_filters_rows` or exact key reads satisfy every conjunct |

<details>
<summary>Algebra nodes, DML execution & access-path details</summary>

- **Algebra ([`subquery/`](../../crates/rizzdb-exec/src/subquery/),
  [`select/`](../../crates/rizzdb-exec/src/select/), [`dml/`](../../crates/rizzdb-exec/src/dml/)):**
  `Statement` variants: `Plan(SelectPlan)`, `WithInitPlans`, `Apply`, `CorrelatedLeftJoin`,
  `LateralJoin`, `TableFunc`, `CteScan`, `WithCtes`. `Source` variants: `OneRow`,
  `Table(TableSource)`, `Aggregate`, `Window`, `ProjectSet`, `Join(JoinPlan)`, `Derived(Statement)`,
  `Union` (`UNION`/`INTERSECT`/`EXCEPT [ALL]`). One vectorized `Batch` evaluator
  ([`expr.rs`](../../crates/rizzdb-exec/src/expr.rs),
  [`vector/`](../../crates/rizzdb-exec/src/vector/)) calls `rizzdb-funcs` (pure scalar built-ins +
  linear-time Thompson NFA regexes); single-row eval and constant folding share it.
- **DML & `Storage`/`Writer`:** `INSERT`/`UPDATE`/`DELETE` run over child query plans (reading
  targets before first write to prevent Halloween self-observation), carry `RowId`s directly for
  single-table plans, apply defaults/bounds/`CHECK`/`ON CONFLICT` in deterministic order, and
  enforce FKs via `rizzdb_exec::check_row_foreign_keys`
  (`RESTRICT`/`NO ACTION`/`CASCADE`/`SET NULL`). `Storage` is the narrow read trait implemented by
  both `Txn` and virtual `pg_catalog`/`information_schema`.
- **Access paths & partial/expression indexes:** `Read::Nothing`, `Read::Points(Vec<Value>)`
  (key-only shortcut when all output cols are exact key cols),
  `Read::Index(IndexId, ranges, IndexKeep)`
  ([ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md),
  [ADR-0029](../adr/0029-ordered-secondary-indexes-as-table-trees.md)), `Read::Bitmap(BitmapScan)`,
  `Read::Rows(RowIds, Vec<IndexId>)`, `Read::Stop(IndexId, ranges, Stop)`
  (`Prefilter::{Bitmap, Rows}`, ties, automatic `fallback` on `max_walk`), and `Read::Full`
  (`TableColumnsScan` with `ScanFilters`, dict/agg pushdown, shredded JSON filters/projs). 3VL
  implication (`rizzdb_sql::implication`) admits partial indexes when
  `WHERE => IndexDef::predicate`, and matches `Facts::expr_cmps` / `expr_ins` / `order_exprs` across
  scans, `LookupJoin`, and `ON CONFLICT`.

</details>

---

## 3. Native JSONB Path-Level Statistics & `ANALYZE`

`ANALYZE [VERBOSE] [table [(col, ...)]]` collects compact path-level statistics for `JSONB` columns
under a read-only snapshot and installs `Arc<JsonbPathStats>` into `EngineInner`'s leaf-ranked
`(TableId, ColumnId)` map (invalidated on `DROP`/`ALTER TABLE`; `TRUNCATE` allocates a fresh
`TableId`; volatile across restarts).

- **Summary structure (`rizzdb_core::json::JsonbPathStats`):** Stores `analyzed_rows`,
  `nonnull_rows`, `total_rows`, `untracked_frac` (upper bound on rows holding paths omitted by the
  path cap), `FLAG_COMPLETE` (all visible rows scanned without path truncation), and sorted
  `JsonbPathRecord`s (`present`, `json_null`, `array`, `string`, `ndistinct`, top-K MCVs, equi-depth
  numeric/text histograms), metered via `QueryMemoryPool`.
- **Conservative selectivity
  ([`jsonb_selectivity.rs`](../../crates/rizzdb-exec/src/jsonb_selectivity.rs)):** Distinguishes
  `->`/`#>` (`present`) from `->>`/`#>>` (`present - json_null`), unwraps typed casts like
  `(doc->>'price')::numeric`, bails out (`None`) on integer segments over `array > 0` or
  `?`/`?|`/`?&` over `array > 0 || string > 0`, and bounds untracked paths by `untracked_frac` when
  `!complete`. Consumed via `Storage::jsonb_path_stats` by `Leaf::rows`, `JoinPlan::order`, and
  [`access/choose.rs`](../../crates/rizzdb-exec/src/access/choose.rs) (`stop_entries`).

---

## 4. Push Pipelines & Pull-Based Streaming Row Cursors

- **Push pipelines ([ADR-0078](../adr/0078-physical-execution-is-push-pipelines-of-sources.md)):**
  Dependency-ordered pipelines pair one **source** (`next` morsels), stateless **transforms**
  (filter, projection, hash-join probe reading sealed `&self` state), and one **sink** (`consume`
  returning continue/done and `finish`; early-done short-circuits `LIMIT`/`EXISTS`). Blocking
  operators terminate one pipeline and materialize the next; drivers are resumable at batch
  boundaries for `pgwire` portals and embedded cursors, keeping sink state local/hash-partitioned
  for future parallel drivers.
- **Pull-based `RowCursor`
  ([`rizzdb-txn/src/row_cursor.rs`](../../crates/rizzdb-txn/src/row_cursor.rs)):** Adapts key and
  ordered-index ranges (including PK via `Tree::Index(pk_id)`,
  [ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md)) into pull-based
  `Batches<'a>` streams (`scan_range_cursor`, `index_ranges_cursor` with `shared_limit` for `IN`
  lists). Opening a cursor overlays the write set, retains `RowId`s/own rows sorted by `RowId`
  (bounded by `MAX_WALK_ENTRY_BYTES = 64 MiB` and query pool), and fetches committed rows per batch
  via one projected `multi_get`, polling cancel every batch.
- **Whole-range read ban:** `scan_range*`, `index_read`, `multi_get`, and `fetch_rows_columns` are
  banned outside `rizzdb-txn` by `cargo xtask check-disallowed` (`whole_range_reads`) unless marked
  `// whole-read: <reason>`
  ([ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)).

---

## 5. Explicit `QueryCtx`, `Resources`, Decode Bounds & Cancellation

No `thread_local!`, global hook, or static carries per-statement state (`xtask` enforced;
[ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)).

- **`Resources` ([`rizzdb-core/src/ctx.rs`](../../crates/rizzdb-core/src/ctx.rs)):** Passed below
  `rizzdb-exec` (`rizzdb-lsm`, `rizzdb-index`, `rizzdb-txn`, `rizzdb-funcs`) exposing
  `check_cancel`, `reserve`/`try_reserve`/`release`, lock-free
  `try_claim_lock_free`/`release_lock_free`
  ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)),
  `try_reclaim_and_retry`
  ([ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)),
  `observe_scan_batch`/`scan_batch_headroom`, and non-defaulted semantic accessors
  (`statement_micros`, `time_zone`, `enum_def`, `is_read_only`, `random_u64`, `hash_seed` — forcing
  `EnumOverlayResources` and `TxnSpillResources` to forward explicitly). `Txn::eval_resources()`
  mints `SnapshotEvalResources` required by `CompiledTableConstraints` across `COPY FROM STDIN` and
  `Database::bulk_load`.
- **`Statement` & `QueryCtx`:** `rizzdb_query::Statement` (`Send + Sync`, in `Arc`) owns
  `QueryMemoryPool` (under `MemoryClass::Query`,
  [ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md)), `Clock` deadline
  ([ADR-0011](../adr/0011-deterministic-io-and-simulation.md)), atomic cancel flag, disconnect
  check, latched `CancelKind`
  ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)), timestamp, `search_path`,
  and `EXPLAIN ANALYZE` stats. `Txn::enter_statement` attaches `SharedResources`;
  `QueryCtx::over(statement)` ([`rizzdb-exec/src/ctx.rs`](../../crates/rizzdb-exec/src/ctx.rs))
  narrows budgets via lock-free `QueryCtxBudget` and optionally attaches `CatalogFnSnapshot`.
- **Reservations, cancel & decode bounds:** Operators hold RAII `Reservation`
  (`grow`/`try_grow`/`shrink`) and `TrackedVec`/`TrackedBuf`/`TrackedHashMap`; `try_grow` never
  latches `MemoryBudgetExceeded`. Cancel is polled at every batch handover and inside long
  intra-batch loops. [`decode_sink.rs`](../../crates/rizzdb-lsm/src/decode_sink.rs)
  (`BoundedDecodeSink`, `BoundedByteSink`, `BoundedColumnSink`, `FsstTable::decompress_bounded`)
  enforces `MAX_DECOMPRESSED_BYTES` (`64 MiB`) *before* allocating, returning zero-alloc `Copy`
  errors (`DecodeBudgetError`, `ColumnDecodeError`, `BlockDecodeError`, `FsstDecodeError`;
  [ADR-0126](../adr/0126-compact-32-byte-error-layout-enum-generated.md)).

---

## 6. Subqueries, Bounded CTE DAG & Spilling Operators

### VFS-Backed Spilling Operators ([`rizzdb-exec/src/spill.rs`](../../crates/rizzdb-exec/src/spill.rs))

On `Reservation::try_grow` refusal, blocking operators allocate private
`query-spill-<16hex>-<8hex>.tmp` files via `Storage::create_spill_file` on `Vfs`
([ADR-0011](../adr/0011-deterministic-io-and-simulation.md)), encoding rows via
`rizzdb_log::codec::{put_row, get_row}` into CRC-32C chunks read back through `FilePool`
([ADR-0106](../adr/0106-unified-bounded-filepool-shared-across-run-and.md)). `Drop for SpillFile`
unlinks immediately; crash recovery sweeps orphan `query-spill-*.tmp` (`is_query_spill_name`).

| Operator | In-Memory Fast Path | Spill Strategy on `try_grow` Refusal |
| --- | --- | --- |
| **Sort / Top-K** | In-memory sort or bounded top-K heap | `RunSorter`: flushes sorted runs and runs bounded fan-in K-way stable merge |
| **Hash Aggregate** (`aggregate/`) | Streaming `Aggregate::fold` over per-statement `FoldMap` ([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md)); `FILTER` + intra-agg `ORDER BY` | Hash-partitions partial `AggState`s and rows to spill files; `SortedAggIter` external-sort dedup for `DISTINCT` aggs (normalizing `STRING_AGG(DISTINCT)` to `Value::Text`) |
| **Hash Join** (`join/`) | Build smaller side in `FoldMap`, probe larger side | Grace partitioned hash join with recursive re-partitioning and chunked block-nested-loop fallback for single-key skew or cross joins |
| **`DISTINCT` / Set Ops** ([`distinct.rs`](../../crates/rizzdb-exec/src/distinct.rs), [`set_op.rs`](../../crates/rizzdb-exec/src/set_op.rs)) | `FoldSet` / streaming `UnionRows` for `UNION [ALL]` | `SpilledDistinctIter` hash-partitioning for `DISTINCT`/`UNION`; `INTERSECT [ALL]` and `EXCEPT [ALL]` use external `RunSorter` + $O(1)$-RAM sorted merge |
| **Window** ([`window/`](../../crates/rizzdb-exec/src/window/)) | Partition-streaming `WindowSpecStream` per `(PARTITION BY, ORDER BY)`; $O(m)$ `InvertibleAgg` & `MonotonicDeque`, $O(\log m)$ `NonNullRange`; shares [`post_proj.rs`](../../crates/rizzdb-exec/src/post_proj.rs) with `ProjectSet` | `RunSorter` sorts partitions externally; `PartitionSpool` spills large partitions and multiplexes the base partition plus all `K` window-call output segments inside **one** shared [`SpillFile`](../../crates/rizzdb-txn/src/txn/spill/query_buffers.rs) via independent [`SpillSegment`](../../crates/rizzdb-txn/src/txn/spill/query_buffers.rs) byte-range cursors (`next_row_metered`, scaled chunk caps `<= 4 KiB` for `K > 4`) |

<details>
<summary>Lazy InitPlanArena, correlated subqueries & bounded CteSpool DAG</summary>

- **Uncorrelated subqueries (`WithInitPlans` & `InitPlanArena`,
  [`subquery/`](../../crates/rizzdb-exec/src/subquery/)):** Non-volatile uncorrelated scalar,
  `EXISTS`, `ARRAY`, `IN`, and row-`IN` subqueries lower inline to
  `TypedExpr::{InitPlan, InitIn, InitRowIn}` slots evaluated lazily on the first live row reaching
  the expression (honoring empty inputs, outer/anti joins, `LIMIT 0`, `HAVING`, `CASE`, `COALESCE`,
  `AND`, `OR`). `InitPlanArena` captures `Env` (`params`, `cte_tables`, `scans`, `rc`, parent
  `InitPlanLookup`), caches results once with RAII `Reservation`s, and streams `WithInitPlans`
  without spooling. Top-level uncorrelated `WHERE ... IN` / row-`IN` pulls batch 1 under
  `SpeculativeGuard` and falls back to a pre-planned spillable `JoinKind::Semi` (`semi_fallback`) on
  pool exhaustion.
- **Correlated & volatile subqueries:** `WHERE [NOT] EXISTS` / `IN` decorrelate into semi/anti joins
  ([`decorrelate.rs`](../../crates/rizzdb-exec/src/decorrelate.rs)). General correlated and volatile
  uncorrelated shapes run via `Apply` / `CorrelatedLeftJoin` / `LateralJoin` with trailing outer
  params, `EnvRef`-owned `ScanFilters` propagated into streaming `LateralRight::open_iter`
  ([`lateral.rs`](../../crates/rizzdb-exec/src/subquery/lateral.rs)), per-distinct-outer-key
  memoization guarded by recursive `is_volatile()`, short-circuit reachability guards for
  `CASE`/`AND`/`OR`, and aggregate-argument pull-down.
- **Bounded CTE DAG & `CteSpool`:** Non-recursive CTEs inline by move only when
  `ref_count == 1 && !recursive && !volatile` (or `NOT MATERIALIZED` when non-volatile and expanded
  nodes `<= MAX_CTE_INLINE_NODES = 2_048`). Other CTEs stay on `BoundSelect::ctes`, execute once
  into spillable `Arc<CteSpool>` (`InMem` or VFS `SpillFile` with independent `SpillReader`s per
  `CteScan` and proactive `scan_batch_headroom` spilling). `WITH RECURSIVE` runs semi-naive fixpoint
  over `CteSpool` with `SqlSetKey` dedup for `UNION`; `WithCtes` streams via `HoldIter` keeping
  `Reservation`s alive until drop.

</details>

---

## 7. Engine-Scoped SQL Plan & Write-Template Caches

Caches live per engine inside `EngineInner::sql_caches` (`OnceLock<Box<dyn Any + Send + Sync>>`,
preserving crate layering per [ADR-0041](../adr/0041-foundation-crate-and-index-crate.md)), with
zero process-global statics:

- **`PlanCache` ([`rizzdb-exec/src/cache.rs`](../../crates/rizzdb-exec/src/cache.rs)):** Keyed by
  `PlanKey { text: Arc<str>, params: Vec<DataType>, env: BindEnvKey }` in a CSPRNG-seeded
  SipHash-1-3 `SipMap` ([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md))
  with FIFO/LRU eviction; `BindEnvKey { catalog_version, time_zone, search_path }` is shared across
  `PlanCache`, `Memo`, `WriteMemo`, `WriteShapeCache`, and pgwire `cached_desc`. SQL
  `> MAX_PLAN_CACHE_SQL_BYTES = 64 KiB` bypasses caching.
- **`WriteShapeCache`
  ([`write_template.rs`](../../crates/rizzdb-query/src/sql/write_template.rs)):** Caches up to `256`
  shapes per engine for unprepared `UPDATE`/`DELETE` via `Parsed::literals_as_params()`, lifting
  `WHERE` and assignment literals to trailing parameters whenever binding types match identically.
- **Isolation:** Each `EngineInner` assigns a process-unique monotonic `engine_id: u64` checked by
  `Memo`/`WriteMemo`. Any DDL commit, `SET TimeZone`, or `SET search_path` yields a new
  `BindEnvKey`; caching is bypassed while staged DDL is active (`plan_catalog_version() == None`).

---

## 8. `EXPLAIN` & `EXPLAIN ANALYZE` Output Format

[`rizzdb-exec/src/explain.rs`](../../crates/rizzdb-exec/src/explain.rs) prints the resolved physical
plan outermost-operator first with two-space child indentation (`Join`, derived tables, `Union`
arms, `SubPlan (once)`, `SubPlan (per row)`):

- **Upper operators:** `Limit n`, `Offset n`, `Sort [key dir]`, `Distinct`, `Project [names]` or
  `HashAggregate group=[...] aggs=[...]`, `Filter <expr>` (shown whenever the read does not answer
  the full filter exactly).
- **Table reads:** `RowPointLookup`, `RowRangeScan`, `OrderedIndex` / `OrderedIndexIn`,
  `IndexExtremes <table> [<col> min|max, ...]`, `BitmapScan`, `JsonBitmapScan`,
  `BitmapFacetAggregate`, `JsonBitmapFacetAggregate`, `BitmapLiveCount`, `BandedBitmapCount`,
  `PreAggJoin`, `FtsIndexScan ... top_k= ties=`, `TableColumnsScan` (`pushdown=`,
  `json_filters=[col.path:Type]`, `json_projs=[col.path:Type]`), and `Empty <table>`. Ordered stop
  reads print `stop=first(n)` / `stop=last(n)` and optional
  `prefilter=<bitmap | JsonBitmap ... candidates=n>`.
- **Stats & `EXPLAIN ANALYZE`:** `SqlQueryStats::plan` records `Lines::read_line`. Plain `EXPLAIN`
  executes uncorrelated `SubPlan (once)` queries so printed paths match real execution.
  `EXPLAIN ANALYZE` appends `Rows: n`, profile counters (`RowsFetched`, phase timings), and
  `QueryAllocScope` heap stats (`alloc_bytes`, `alloc_count`, `peak_live_bytes`;
  [ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).
