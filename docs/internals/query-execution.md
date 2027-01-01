# Query Planning & Execution

This specification describes RizzDB's columnar batch representation, unified logical algebra and
staged optimizer (`rizzdb-exec`), native JSONB path statistics, push/pull execution pipelines,
explicit `QueryCtx`/`Resources` memory and cancellation contracts, spilling blocking operators,
engine-scoped plan caches, and `EXPLAIN` output. For SQL parsing, types, and binding, see
[sql-and-types.md](sql-and-types.md); for memory arbitration and storage I/O, see
[memory-and-io.md](memory-and-io.md) and [storage-and-wal.md](storage-and-wal.md).

## 1. Columnar `Batch` Model & Byte-Capped Batching

Operators and storage exchange immutable columnar batches ([`rizzdb-core/src/batch.rs`](../../crates/rizzdb-core/src/batch.rs),
[ADR-0009](../adr/0009-own-batch-type-arrow-later.md)):

- **Scan vs. result batches:** Scan batches are `Batch { row_ids: Vec<RowId>, columns: Vec<Column> }`
  so MVCC rechecks ([ADR-0008](../adr/0008-bitmap-index-candidate-superset.md)) and delta merges work
  uniformly. Query outputs (`ResultBatch` / `ResultSet`) drop `row_ids` because projections and
  aggregates carry no row identity; rows are materialized only at row-oriented API boundaries.
- **Logical `Column` over physical `ColumnVec`:** Each `Column` carries `data_type: DataType`,
  `data: ColumnVec`, and `validity: Vec<bool>` (one byte per slot; NULL slots hold a physical type
  default). `ColumnVec` has 13 variants: `Int16`, `Int32`, `Int64`, `Int128`, `Interval`, `Float32`,
  `Float64`, `Bool`, `Text(Vec<Arc<str>>)`, `Json(Vec<Json>)`, `Dict(Dict)`, `Bytes(Vec<Arc<[u8]>>)`,
  and `Array(Vec<ArrayVal>)`. `Dict` holds `u32` codes into a shared sorted dictionary plus
  batch-local `extra` strings so columnar scans pass encoded text directly to kernels; `Column`
  equality is logical across `Text` and `Dict`.
- **Byte-capped batching & wide-row protection ([ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)):**
  - Execution batches cap at `8,192` rows or `256 KiB` of value bytes (`OUT_BATCH_BYTES`,
    `ORDERED_BATCH_BYTES`, [`row_cursor::BATCH_BYTES`](../../crates/rizzdb-txn/src/row_cursor.rs#BATCH_BYTES)), whichever comes first, with an attached RAII
    `Reservation` living as long as the batch. A single oversized value produces a 1-row batch.
  - Initial batches stay small before row width is observed: `FIRST_BATCH_ROWS = 4` in `RowCursor`
    and `64` in `BatchStream` (preventing wide-row first-batch spikes while keeping point/top-N
    reads cheap).
  - Storage row-tree chunks and columnar scan groups cap at ~`4 MiB` of decoded values (columnar
    group slices estimate decoded size as `stored_bytes * 8` to bound worst-case FSST expansion).
    Row-scan text dictionaries materialize past `1 MiB` of strings.

## 2. Unified Logical Algebra, Staged Optimizer & Physical Plan

`rizzdb-exec` is the single query planner and executor (`prepare(bound) -> Option<Prepared>`,
`prepare_write(bound, writer) -> Option<PreparedWrite>`, streaming `Output<'a>` of `ResultBatch`es;
[ADR-0079](../adr/0079-one-logical-plan-algebra-staged-optimizer-and.md)). No parser AST crosses
into `rizzdb-exec`: inputs are finalized `BoundStatement` / `BoundSelect` / `TypedExpr` trees with
integer `SlotId`s and explicit `Param` nodes ([ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md)).

**Algebra nodes ([`subquery/`](../../crates/rizzdb-exec/src/subquery/), [`select/`](../../crates/rizzdb-exec/src/select/), [`dml/`](../../crates/rizzdb-exec/src/dml/)):**
- **`Statement`:** `Plan(SelectPlan)`, `WithInitPlans` (lazy uncorrelated subqueries), `Apply`,
  `CorrelatedLeftJoin`, `LateralJoin`, `TableFunc`, `CteScan`, `WithCtes`.
- **`Source`:** `OneRow`, `Table(TableSource)`, `Aggregate`, `Window`, `ProjectSet` (target-list
  SRFs), `Join(JoinPlan)`, `Derived(Statement)`, `Union` (`UNION`/`INTERSECT`/`EXCEPT [ALL]`).
- **Expressions:** One vectorized `Batch` evaluator ([`expr.rs`](../../crates/rizzdb-exec/src/expr.rs), [`vector/`](../../crates/rizzdb-exec/src/vector/)) calling
  `rizzdb-funcs` pure scalar built-ins and linear-time Thompson NFA regexes (`rizzdb-funcs` depends
  only on `rizzdb-core`). A single row evaluates as a 1-row batch; constant folding shares the same
  evaluator.
- **DML & `Storage`/`Writer`:** `INSERT`, `UPDATE`, and `DELETE` run over child query plans
  (reading targets completely before the first write so statements never observe their own writes),
  carry `RowId`s directly for single-table target plans, apply defaults/bounds/`CHECK`/`ON CONFLICT`
  in deterministic order, and validate referential integrity via `rizzdb_exec::check_row_foreign_keys`
  (recursively bounded `RESTRICT`/`NO ACTION`/`CASCADE`/`SET NULL`). `Storage` is the narrow read
  trait implemented by both `Txn` and virtual `pg_catalog`/`information_schema` overlays.

**Fixed optimizer stages:**
1. **Validation & simplification:** `check_outer_aggregates`, `check_grouping`, constant folding,
   boolean simplification, and **lossless planner unwrapping** (`access::unwrap_lossless_column`,
   `DataType::is_lossless_order_preserving_cast`, `DataType::coerce_cmp_for_target`, exact-scale
   `DataType::bind_param_value`). Cast/cross-width predicates (`CAST($1 AS BIGINT)`, `int2 = int4`)
   unwrap onto index/PK/zone-map bounds (folding impossible equalities to `Read::Nothing`, guarding
   `Float32`/`Float64` and session-TZ-dependent `TIMESTAMPTZ` casts).
2. **CTE resolution, derived flattening & decorrelation:** Bounded CTE inlining (`inline_ctes`),
   bound-IR derived-table flattening (`flatten_derived`, pushing outer filters to base tables when
   the inner query has no grouping, `DISTINCT`, `ORDER BY`, `LIMIT`, outer references, or volatility), and `decorrelate`
   (rewriting `WHERE` correlated `[NOT] EXISTS`/`IN` conjuncts into semi/anti-joins).
3. **Predicate/limit pushdown & projection pruning:** Extracts column/expression comparisons, `IN`
   sets, `LIKE` patterns, keyset `OR` bounds, and JSON path predicates into `TableSource::facts` and
   `ScanFilters`, pruning unread columns and pushing shredded `JsonPathProj` gathers into storage.
4. **Execution-time join ordering & strategy (`JoinPlan::order`):** Inner-join chains resolve their
   order at execution from live table row estimates, index/bitmap selectivity, and JSONB `ndistinct`
   stats (starting from the smallest table and greedily adding the connected table yielding the
   fewest rows; outer joins preserve SQL order). When one side is small (`<= 1,024` rows) and the
   other is keyed (single-column PK or leading index column), the join picks `LookupJoin`; otherwise
   the smaller side builds a hash table and the larger streams. PK-joined queries with `ORDER BY`
   on the leading table and constant `LIMIT` read in ordered windows.
5. **Execution-time cost-based access-path selection ([`access/choose.rs`](../../crates/rizzdb-exec/src/access/choose.rs), [`cost.rs`](../../crates/rizzdb-exec/src/cost.rs)):** Resolves
   `Read` per table scan using bound parameter values, live indexes, and cost models
   (`estimate_ordered_vs_scan`, `estimate_bitmap_vs_scan`):
   - `Read::Nothing` (contradictory/empty predicates), `Read::Points(Vec<Value>)` (single-column PK
     point/`IN` lookup with key-only shortcut when all output columns are exact key columns),
     `Read::Index(IndexId, ranges, IndexKeep)` (unified ordered index + PK unique index per
     [ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md) and
     [ADR-0029](../adr/0029-ordered-secondary-indexes-as-table-trees.md)), `Read::Bitmap(BitmapScan)`,
     `Read::Rows(RowIds, Vec<IndexId>)` (JSON-path bitmap candidates), `Read::Stop(IndexId, ranges,
     Stop)` (ordered scan with `Prefilter::{Bitmap, Rows}`, tie handling, and automatic `fallback`
     if `max_walk` trips), and `Read::Full` (`TableColumnsScan` with scan-level `ScanFilters`,
     columnar dictionary/aggregate pushdown, and shredded JSON filters/projections).
   - **Partial & expression indexes:** Uses 3VL predicate implication (`rizzdb_sql::implication`) to
     admit partial indexes when `WHERE` implies `IndexDef::predicate`, and matches `Facts::expr_cmps`
     / `expr_ins` / `order_exprs` against `IndexDef` expression keys across scans, `LookupJoin`, and
     `ON CONFLICT` inference.
   - **Specialized pushdowns:** `IndexExtremes` (`MIN`/`MAX` from index ends), `BitmapFacetAggregate`
     / `JsonBitmapFacetAggregate` / `BitmapLiveCount` / `BandedBitmapCount`, `FtsIndexScan`
     (Block-Max WAND top-K), and `PreAggJoin`.
6. **Order & limit enforcement:** Elides `Sort` when the chosen access path already delivers the
   required order, fuses `Sort + Limit` into bounded top-K, and strips redundant `Filter` when
   `Storage::scan_filters_rows` or exact key reads answer every conjunct.

## 3. Native JSONB Path-Level Statistics & `ANALYZE`

`ANALYZE [VERBOSE] [table [(col, ...)]]` collects compact path-level statistics for `JSONB` columns
under a read-only MVCC snapshot and installs `Arc<JsonbPathStats>` into `EngineInner`'s leaf-ranked
`(TableId, ColumnId)` map (invalidated on `DROP TABLE` / reaping and `ALTER TABLE`; `TRUNCATE` gets
a fresh `TableId`; volatile across restarts until re-analyzed):

- **Summary structure (`rizzdb_core::json::JsonbPathStats`):** Stores header counts (`analyzed_rows`,
  `nonnull_rows`, `total_rows`), `untracked_frac` (upper bound on fraction of rows holding any
  path omitted by the path cap), `FLAG_COMPLETE` (set only if every visible row was scanned without
  truncating paths), and a sorted vector of `JsonbPathRecord`s keyed by segment path. Each record
  holds `present`, `json_null`, `array`, and `string` counts, `ndistinct`, top-K MCVs (canonical
  text, optional numeric `f64`, frequency), and equi-depth numeric or text histograms. Collection is
  bounded in rows, paths, depth, key/value sizes, and samples, and metered via `QueryMemoryPool`.
- **Conservative selectivity invariants ([`rizzdb-exec/src/jsonb_selectivity.rs`](../../crates/rizzdb-exec/src/jsonb_selectivity.rs)):**
  - Distinguishes `->`/`#>` (`present`) from `->>`/`#>>` (`present - json_null`) and unwraps typed
    casts such as `(doc->>'price')::numeric` onto the terminal-text path record.
  - Bails out (`None` -> default heuristic) when an integer-like segment traverses any prefix with
    `array > 0`, or when `?`/`?|`/`?&` targets a prefix with `array > 0 || string > 0`.
  - Never estimates `~0` for an untracked path when `!complete`: bounds presence by `untracked_frac`.
  - Exposed via `Storage::jsonb_path_stats` and consumed by `Leaf::rows`, `JoinPlan::order` (path
    `ndistinct`), and [`access/choose.rs`](../../crates/rizzdb-exec/src/access/choose.rs) (`stop_entries`).

## 4. Push Pipelines & Pull-Based Streaming Row Cursors

**Push pipeline model ([ADR-0078](../adr/0078-physical-execution-is-push-pipelines-of-sources.md)):**
- Physical execution organizes plans into dependency-ordered pipelines: one **source** (handing out
  morsels via `next`), stateless **transforms** (filter, projection, hash-join probe reading sealed
  shared state via `&self`), and one **sink** (per-worker local state with `consume -> Flow::{More,
  Done}` and `finish`; `Done` short-circuits `LIMIT`/`EXISTS`).
- Blocking operators terminate one pipeline and materialize the source or shared state of the next.
- Drivers are resumable at batch boundaries so `pgwire` portals and embedded cursors stream rows
  incrementally without materializing full result sets. Operators hold no `&mut` state outside
  sink-local state, avoid cross-pipeline per-value refcounted string churn, and hash-partition
  growing sink states so parallel drivers require zero operator rewrites.

**Pull-based streaming storage cursors ([`rizzdb-txn/src/row_cursor.rs`](../../crates/rizzdb-txn/src/row_cursor.rs)):**
- `rizzdb_txn::RowCursor` adapts key and ordered-index ranges (including primary keys via unified
  `Tree::Index(pk_id)`, [ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md)) into
  pull-based `Batches<'a>` streams (`scan_range_cursor`, `index_ranges_cursor` with `shared_limit`
  for `IN` lists).
- Opening a cursor overlays the index tree with the transaction's write set, retains `RowId`s and
  own row images sorted by `RowId` (charged to the query memory pool; ordered walks bail out past
  `MAX_WALK_ENTRY_BYTES = 64 MiB` or pool exhaustion), and fetches committed rows per batch via one
  projected `multi_get` under a read guard, polling cancellation on every batch.
- Whole-range `Vec`/`Batch` read helpers (`scan_range*`, `index_read`, `multi_get`,
  `fetch_rows_columns`) are banned outside `rizzdb-txn` by `cargo xtask check-disallowed`
  (`whole_range_reads` across `rizzdb-exec`, `rizzdb-query`, `rizzdb-server`, `rizzdb`) unless the
  call site carries an explicit `// whole-read: <reason>` justification
  ([ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)).

## 5. Explicit `QueryCtx`, `Resources`, Decode Bounds & Cancellation

No `thread_local!`, global hook, or static carries per-statement state (enforced across execution
and storage crates by `cargo xtask check-disallowed`; [ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)):

- **`Resources` ([`rizzdb-core/src/ctx.rs`](../../crates/rizzdb-core/src/ctx.rs)):** Trait passed below `rizzdb-exec` (`rizzdb-lsm`,
  `rizzdb-index`, `rizzdb-txn`, `rizzdb-funcs`) exposing `check_cancel`, `reserve`, `try_reserve`,
  `release`, lock-free `try_claim_lock_free` / `release_lock_free` for `BoundedAlloc`
  ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)),
  `try_reclaim_and_retry` ([ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)),
  `observe_scan_batch` / `scan_batch_headroom`, and non-defaulted semantic accessors
  `statement_micros`, `time_zone`, `enum_def`, `is_read_only`, `random_u64`, and `hash_seed` (so
  every delegating wrapper—including `EnumOverlayResources` and `TxnSpillResources`—must forward
  them explicitly). `Txn::eval_resources()` mints a `SnapshotEvalResources` proof token required by
  `CompiledTableConstraints` so `COPY FROM STDIN` and `Database::bulk_load` cannot evaluate
  `DEFAULT`/`CHECK` expressions against a bare `Statement` lacking catalog enums.
- **`Statement` & `QueryCtx`:** `rizzdb_query::Statement` (`Send + Sync`, in `Arc`) owns the
  statement's `QueryMemoryPool` account (backed by the engine-wide `MemoryManager` under
  `MemoryClass::Query`, [ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md)),
  `Clock` deadline ([ADR-0011](../adr/0011-deterministic-io-and-simulation.md)), atomic cancel flag,
  client disconnect check, latched `CancelKind` ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)),
  statement timestamp, `search_path`, and `EXPLAIN ANALYZE` stats. `Txn::enter_statement` attaches
  `SharedResources` to the transaction for storage/index/cursor reads (including cancellable `LIKE`
  filters). `QueryCtx::over(statement)` ([`rizzdb-exec/src/ctx.rs`](../../crates/rizzdb-exec/src/ctx.rs)) narrows budgets via lock-free
  `QueryCtxBudget` atomics and optionally attaches `CatalogFnSnapshot`.
- **Pre-allocation reservations & `Tracked*` containers:** Every growing operator holds an RAII
  `Reservation` (`grow`, `try_grow`, `shrink`; refunds on drop) and uses `BoundedAlloc`-backed
  `TrackedVec`, `TrackedBuf`, and `TrackedHashMap` ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).
  `try_grow` calls `try_reserve` *without* latching `MemoryBudgetExceeded`, allowing spilling
  operators to flush cleanly.
- **Cooperative cancellation:** Checked at every batch handover by drivers/iterators and inside
  long intra-batch loops (hash build, merge, sort, regex, `LIKE`).
- **By-construction storage decode bounds ([`rizzdb-lsm/src/decode_sink.rs`](../../crates/rizzdb-lsm/src/decode_sink.rs)):** `BoundedDecodeSink`,
  `BoundedByteSink`, and `BoundedColumnSink` enforce `MAX_DECOMPRESSED_BYTES` (`64 MiB`) *before*
  allocating or growing decode buffers (including `FsstTable::decompress_bounded`, eliminating
  `src.len() * 8` pre-allocation bombs), returning zero-allocation `Copy` errors
  (`DecodeBudgetError`, `ColumnDecodeError`, `BlockDecodeError`, `FsstDecodeError`;
  [ADR-0126](../adr/0126-compact-32-byte-error-layout-enum-generated.md)).

## 6. Correlated Subqueries, Bounded CTE DAG & Spilling Operators

**Subqueries & CTE DAG ([`rizzdb-exec/src/subquery/`](../../crates/rizzdb-exec/src/subquery/)):**
- **Uncorrelated subqueries (`WithInitPlans` & `InitPlanArena`):** Non-volatile uncorrelated
  scalar, `EXISTS`, `ARRAY`, `IN`, and row-`IN` subqueries lower inline to
  `TypedExpr::{InitPlan, InitIn, InitRowIn}` slots evaluated lazily on the first live row that
  actually reaches the expression (honoring empty inputs, `LEFT`/`RIGHT`/`FULL`/`ANTI` joins,
  `LIMIT 0` short-circuiting, `HAVING`, `CASE`, `COALESCE`, `AND`, and `OR` without eager
  execution or empty-probe heuristics). `InitPlanArena` captures the defining query level's
  `Env` (`params`, `cte_tables`, `scans`, `rc`, and parent `InitPlanLookup`), caches results once
  with RAII `Reservation`s, and streams `WithInitPlans` output directly without spooling. Top-level
  uncorrelated `WHERE ... IN` / row-`IN` conjuncts pull batch 1 under `SpeculativeGuard` and fall
  back cleanly to a pre-planned spillable `JoinKind::Semi` (`semi_fallback`) if set
  materialization exceeds `QueryMemoryPool`.
- **Correlated & volatile subqueries:** `WHERE` `[NOT] EXISTS` / `IN` conjuncts decorrelate into
  semi/anti joins ([`decorrelate.rs`](../../crates/rizzdb-exec/src/decorrelate.rs)). General correlated and volatile uncorrelated shapes run via
  `Apply` / `CorrelatedLeftJoin` / `LateralJoin` with outer slots passed as trailing parameters,
  per-distinct-outer-key memoization guarded by exhaustive recursive `is_volatile()`, short-circuit
  reachability guards for `CASE`/`AND`/`OR` (never executing unreachable erroring branches), and
  aggregate-argument pull-down.
- **Bounded CTE DAG & `CteSpool`:** Non-recursive CTEs inline by move only when
  `ref_count == 1 && !recursive && !volatile` (or under `NOT MATERIALIZED` when non-volatile and
  cumulative expanded nodes stay within `MAX_CTE_INLINE_NODES = 2_048`). Volatile, recursive,
  `MATERIALIZED`, multi-use, and cap-exceeding CTEs remain on `BoundSelect::ctes` and execute once
  into a shared spillable `Arc<CteSpool>` (`InMem` or VFS `SpillFile` with independent
  `SpillReader`s per `CteScan` and proactive `scan_batch_headroom` spilling). `WITH RECURSIVE`
  executes a semi-naive fixpoint loop over `CteSpool` with `SqlSetKey` deduplication for `UNION`.
  `WithCtes` streams via `HoldIter` keeping CTE `Reservation`s alive until iterator drop.

**VFS-backed disk spilling ([`rizzdb-exec/src/spill.rs`](../../crates/rizzdb-exec/src/spill.rs)):**
- On `Reservation::try_grow` refusal, blocking operators allocate private
  `query-spill-<16hex>-<8hex>.tmp` files via `Storage::create_spill_file` on the engine `Vfs`
  ([ADR-0011](../adr/0011-deterministic-io-and-simulation.md)), encoding rows with
  `rizzdb_log::codec::{put_row, get_row}` into CRC-32C-framed chunks read back through the shared
  bounded `FilePool` ([ADR-0106](../adr/0106-unified-bounded-filepool-shared-across-run-and.md)).
  `Drop for SpillFile` unlinks immediately on completion, early `LIMIT`, cancel, or error; crash
  recovery sweeps orphan `query-spill-*.tmp` files (`is_query_spill_name`).

| Operator | In-Memory Fast Path | Spill Strategy on `try_grow` Refusal |
| --- | --- | --- |
| **Sort / Top-K** | In-memory sort or bounded top-K heap. | `RunSorter`: flushes sorted runs and runs bounded fan-in K-way stable merge. |
| **Hash Aggregate** (`aggregate/`) | Streaming `Aggregate::fold` over per-statement `FoldMap` ([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md)); supports `FILTER` and intra-agg `ORDER BY`. | Hash-partitions partial `AggState`s and remaining rows to spill files; `SortedAggIter` external-sort dedup for `DISTINCT` aggs (normalizing `STRING_AGG(DISTINCT)` to `Value::Text`). |
| **Hash Join** (`join/`) | Build smaller side in `FoldMap`, probe larger side. | Grace partitioned hash join with recursive re-partitioning and chunked block-nested-loop fallback for single-key skew or cross joins. |
| **`DISTINCT` / Set Ops** ([`distinct.rs`](../../crates/rizzdb-exec/src/distinct.rs), [`set_op.rs`](../../crates/rizzdb-exec/src/set_op.rs)) | `FoldSet` / streaming `UnionRows` for `UNION [ALL]`. | `SpilledDistinctIter` hash-partitioning for `DISTINCT`/`UNION`; `INTERSECT [ALL]` and `EXCEPT [ALL]` use external `RunSorter` + $O(1)$-RAM sorted merge. |
| **Window** ([`window/`](../../crates/rizzdb-exec/src/window/)) | Partition-streaming `WindowSpecStream` per unique `(PARTITION BY, ORDER BY)`; $O(m)$ `InvertibleAgg` & `MonotonicDeque`, $O(\log m)$ `NonNullRange` binary search; shares [`post_proj.rs`](../../crates/rizzdb-exec/src/post_proj.rs) with `ProjectSet`. | `RunSorter` sorts partitions externally; `PartitionSpool` spills single huge partitions to `SpillFile`. |

## 7. Engine-Scoped SQL Plan & Write-Template Caches

Plan and write-template caches are owned per engine instance inside `EngineInner::sql_caches`
(`OnceLock<Box<dyn Any + Send + Sync>>`, preserving crate layering per
[ADR-0041](../adr/0041-foundation-crate-and-index-crate.md)), with zero process-global statics:

- **`PlanCache` ([`rizzdb-exec/src/cache.rs`](../../crates/rizzdb-exec/src/cache.rs)):** Keyed by `PlanKey { text: Arc<str>, params:
  Vec<DataType>, env: BindEnvKey }` inside a CSPRNG-seeded SipHash-1-3 `SipMap`
  ([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md)) with FIFO/LRU eviction,
  where `BindEnvKey { catalog_version, time_zone, search_path }` is shared across `PlanCache`,
  `Memo`, `WriteMemo`, `WriteShapeCache`, and pgwire `cached_desc`. SQL texts above
  `MAX_PLAN_CACHE_SQL_BYTES = 64 KiB` bypass caching. Because access paths and join orders resolve
  at execution from live estimates and parameter values, cached plans adapt automatically to data
  growth and parameter selectivity without replanning.
- **`WriteShapeCache` ([`rizzdb-query/src/sql/write_template.rs`](../../crates/rizzdb-query/src/sql/write_template.rs)):** Caches up to `256` shapes per
  engine (keyed by `BindEnvKey`) for unprepared `UPDATE`/`DELETE` statements via
  `Parsed::literals_as_params()`, lifting `WHERE` and assignment literals to trailing parameters
  whenever binding types each lifted parameter identically to its literal.
- **Isolation & bypass invariants:** Each `EngineInner` assigns a process-unique monotonic
  `engine_id: u64` checked by prepared `Memo` / `WriteMemo` handles so independent or recreated
  databases never collide. Any DDL commit, `SET TimeZone`, or `SET search_path` yields a distinct
  `BindEnvKey`, and caching is bypassed while uncommitted staged DDL is active
  (`plan_catalog_version() == None`).

## 8. `EXPLAIN` & `EXPLAIN ANALYZE` Output Format

[`rizzdb-exec/src/explain.rs`](../../crates/rizzdb-exec/src/explain.rs) prints the resolved physical plan outermost-operator first with
two-space child indentation (`Join`, derived tables, `Union` arms, `SubPlan (once)`, `SubPlan (per
row)`):

- **Upper pipeline operators:** `Limit n`, `Offset n`, `Sort [key dir]`, `Distinct`, `Project
  [names]` or `HashAggregate group=[...] aggs=[...]`, `Filter <expr>` (printed whenever the read
  does not answer the full filter exactly; rechecks all conjuncts).
- **Table read labels:** `RowPointLookup`, `RowRangeScan`, `OrderedIndex` / `OrderedIndexIn`,
  `IndexExtremes <table> [<col> min|max, ...]`, `BitmapScan`, `JsonBitmapScan` (listing all
  intersected bitmap indexes), `BitmapFacetAggregate`, `JsonBitmapFacetAggregate`,
  `BitmapLiveCount`, `BandedBitmapCount`, `PreAggJoin`, `FtsIndexScan ... top_k= ties=`,
  `TableColumnsScan` (annotating `pushdown=`, `json_filters=[col.path:Type]`,
  `json_projs=[col.path:Type]`), and `Empty <table>`. Ordered stop reads print `stop=first(n)` /
  `stop=last(n)` and optional `prefilter=<bitmap | JsonBitmap ... candidates=n>`.
- **Stats & `EXPLAIN ANALYZE`:** `SqlQueryStats::plan` records the first table-read line
  (`Lines::read_line`). Plain `EXPLAIN` executes uncorrelated `SubPlan (once)` queries so printed
  access paths match real execution. `EXPLAIN ANALYZE` executes the statement and appends actual
  `Rows: n`, profile counters (`RowsFetched`, phase timings), and `QueryAllocScope` per-query heap
  metrics (`alloc_bytes`, `alloc_count`, `peak_live_bytes`;
  [ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).
