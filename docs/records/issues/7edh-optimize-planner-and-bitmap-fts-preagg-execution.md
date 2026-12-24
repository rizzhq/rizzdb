---
id: IS-7edh
title: "Optimize planner and bitmap/FTS/PreAgg execution paths surfaced by full demo flow audit"
status: done
priority: P1
depends: []
created: 2026-12-24
closed: 2026-12-24
---

# IS-7edh — Optimize planner and bitmap/FTS/PreAgg execution paths surfaced by full demo flow audit

## Goal

Systematically eliminate the general-purpose planner, ordered-scan, bitmap-algebra, columnar-scan,
star-schema pre-aggregation, and write-path bottlenecks surfaced by auditing all 41 user-facing
flows of the 1M-product `demo-shop` over `pgwire`.

## Scope

1. **Planner access-path cost & bounded-stop dominance (`crates/rizzdb-exec/src/access.rs`):**
   - Prevent unfiltered full-index `Read::Stop` scans (`u.answered == 0` with un-prefiltered
     residual equalities) from unconditionally overriding selective equality `Read::Index` lookups
     whose block-level estimate falls below `RANGE_ESTIMATE_MIN_ENTRIES`.
   - Compute partition-scoped selectivity `|set| / max(entries, |set|)` for `Prefilter::Rows` when
     the ordered index's fixed equality prefix is already included in `cand_rows`.
2. **Bounded walk + fallback & zero-alloc reverse cursor (`rizzdb-lsm`, `rizzdb-store`,
   `rizzdb-txn`, `rizzdb-exec`):**
   - Add `RevMergeCursor::prev_key_into` mirroring forward `next_key_into` and eliminate per-key
     `Box<[u8]>` / `Key` clone overhead in `LsmAuthority::index_entries`.
   - Cap correlated `Read::Stop` walks under `Prefilter::Rows` (both secondary `OrderedIndex` and
     PK `RowRangeScan`) and fall back cleanly to scanning the candidate set into the bounded Top-N
     heap.
3. **Unified bitmap candidate algebra (`rizzdb-index`, `rizzdb-txn`, `rizzdb-exec`):**
   - Support range predicates (`>`, `>=`, `<`, `<=`, `BETWEEN`) on unbanded discrete bitmap columns
     (`bitmap_range_rows`) and extract exact `Candidates` for banded bitmap range predicates
     (`banded_bitmap_rows` with vectorized `Int64` edge filtering) directly inside
     `exact_bitmap_filter_rows` so `BitmapFacetAggregate`, `JsonBitmapFacetAggregate`, `IndexCount`,
     `IndexExtremes`, and `Prefilter::Rows` all compose cleanly.
   - Add general conditional-count bitmap pushdown for ungrouped `SUM(CASE WHEN <pred> THEN 1 ELSE
     0 END)` / `COUNT(*) FILTER (WHERE <pred>)` over bitmap-indexed columns while preserving exact
     SQL `NULL` semantics on 0-row inputs.
4. **Shredded JSON projection on `BitmapScan` / large `Read::Rows` (`rizzdb-lsm`, `rizzdb-store`,
   `rizzdb-txn`, `rizzdb-exec`):**
   - Avoid materializing 100k+ full `Value::Json` documents on `TableStorage::Column` by streaming
     columnar scans with `json_projs` and/or accurate planner cost accounting for JSON reconstruction.
5. **Two-stage star-schema `PreAggJoin` (`crates/rizzdb-exec/src/pre_agg_join.rs`):**
   - Generalize `PreAggJoin` to push combinable aggregates (`COUNT`/`SUM`/`MIN`/`MAX`) below PK-FK
     joins even when `GROUP BY` references non-PK dimension columns (without requiring `LIMIT`) via
     Stage-1 `fact.fk` pre-aggregation + dim PK lookup + Stage-2 re-aggregation.
6. **Unchanged-column skip on `UPDATE` & `checkout` batching (`rizzdb-txn`, `rizzdb-demo-shop`):**
   - Skip untouched `JSON_BITMAP` / `FTS` pre-image & blob fetches on `WriteOp::Patch` in
     `prepare_derived_indexes`; batch `SELECT ... FOR UPDATE` (`IN (...) ORDER BY id`) and
     multi-row `INSERT INTO order_items` in `pg_shop.rs`.

## Outcome

Implemented all six general-purpose planner, execution, and write-path optimizations:

1. **Planner access-path cost & bounded-stop dominance (`crates/rizzdb-exec/src/access.rs`):**
   - Prevented un-prefiltered `Read::Stop` scans with residual equality predicates (`pre.is_none() && eqs > 0`) from setting `bounded = true` and overriding selective equality `Read::Index` lookups whose block estimate falls below `RANGE_ESTIMATE_MIN_ENTRIES`.
   - Computed partition-scoped `Prefilter::Rows` selectivity `|set| / max(entries, |set|)` when the ordered index's fixed prefix slots are already subsumed by `cand_rows`.
   - Refined unbounded `IndexKeep::All` range estimates below `RANGE_ESTIMATE_MIN_ENTRIES` using exact unbanded bitmap cardinality when available so wide partitions do not under-price against shredded columnar scans.
2. **Zero-alloc reverse cursor & bounded walk cap (`rizzdb-lsm`, `rizzdb-store`, `rizzdb-txn`, `rizzdb-exec`):**
   - Added `RevMergeCursor::prev_key_into` and switched reverse `LsmAuthority::index_entries` scans to reuse key buffers instead of allocating `Box<[u8]>` per key.
   - Added `Txn::index_range_filter_limit_columns_bounded` (`Cut::max_walk`) and wired a `(set.len() * 2).max(65_536)` walk cap on `Prefilter::Rows` `Read::Stop` walks in `SelectPlan`, falling back cleanly to streaming `rows_by_ids` into the bounded Top-N sort when correlated distributions exhaust the walk budget.
3. **Unified bitmap candidate algebra (`crates/rizzdb-exec/src/{access.rs,select.rs,aggregate.rs}`):**
   - Extended `bitmap_conds` to coalesce range predicates (`>`, `>=`, `<`, `<=`) on low-cardinality unbanded bitmap columns (`<= 256` distinct values) into exact `FacetSelect` conditions, tracked per-condition answered conjunct counts (`BitmapConds::cond_answered`), and guarded `Prefilter::Bitmap` against double-counting range-bounded ordered-index slots.
   - Refactored banded bitmap range resolution into `banded_bitmap_rows` with a vectorized `ColumnVec::Int64` edge-band filter, wired it into `exact_bitmap_filter_rows_with_base` (and zero-IO `can_exact_bitmap_filter` for `EXPLAIN`), and unified `BitmapFacetAggregate`, `JsonBitmapFacetAggregate`, `IndexExtremes`, `IndexCount`, and FTS candidate intersections onto it.
   - Added general `BitmapConditionalAggregate` pushdown for ungrouped `COUNT(*)`, `COUNT(*) FILTER (WHERE ...)`, `COUNT(CASE ...)`, and `SUM(CASE WHEN ... THEN 1 [ELSE 0] END)` over bitmap-indexed columns in a single `Storage::facet_counts` call while preserving exact SQL `NULL` semantics.
4. **Accurate unshredded JSON reconstruction cost (`crates/rizzdb-exec/src/{access.rs,select.rs}`):**
   - Added `Target::fetch_cols` via `TableSource::target` charging `+40` per unshredded JSON column reconstructed on `TableStorage::Column` so large filtered JSON-projection aggregations select shredded `TableColumnsScan` over full-JSON `BitmapScan` / `OrderedIndex`.
5. **Two-stage star-schema `PreAggJoin` (`crates/rizzdb-exec/src/pre_agg_join.rs`):**
   - Generalized `PreAggJoin` to push combinable aggregates (`COUNT`, `SUM`, `MIN`, `MAX`, `BOOL_AND`, `BOOL_OR`) below PK-FK inner joins even when `GROUP BY` omits `dim.pk`, merging distinct dimension PKs that share a `dim_groups` key via metered Stage-2 algebraic re-aggregation (`reagg`), enabled for star-schema fan-in (`dim_rows <= 65_536`, `fact_rows >= 4 * dim_rows`, `dim_filter.is_none()`).
6. **Untouched derived-column skip on `Patch` & `checkout` batching (`rizzdb-txn`, `rizzdb-demo-shop`):**
   - Restricted `prepare_derived_indexes` pre-image projections and blob resolution on `WriteOp::Patch` to derived indexes actually touched by the patched columns (with lazy projection lookups in `bitmap_segments.rs` and `fts.rs`).
   - Batched `PgShopApp::checkout` to a single deterministic `SELECT ... WHERE id IN (...) ORDER BY id FOR UPDATE` and a single multi-row `INSERT INTO order_items VALUES ...`.

Verified with new differential/MVCC/EXPLAIN tests in `crates/rizzdb-query/tests/fast/sql/{json_facets.rs,joins.rs,ordered_index.rs}` and full `scripts/check-closeout.py --pre-push`.

