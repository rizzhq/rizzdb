---
id: IS-b3s7
title: "Unified SQL bitmap and JSON-bitmap aggregate and facet pushdown"
status: done
priority: P1
milestone: MS-0046
depends: [IS-8kbr]
created: 2026-12-24
closed: 2026-12-24
---

# IS-b3s7 — Unified SQL bitmap and JSON-bitmap aggregate and facet pushdown

## Goal

Eliminate full-table scans and row-by-row JSON re-parsing for SQL facet and count queries over
bitmap-indexed scalar and JSON columns by routing SQL aggregates through RizzDB's existing unified
bitmap / JSON-bitmap index layer (matching `refs/meilisearch/crates/milli/src/search/facet/facet_distribution.rs`
and reusing `Txn::try_facet_counts_filtered` / `Txn::json_bitmap_facet_counts`).

## Scope

- Expose MVCC-exact bitmap and JSON-bitmap count/facet execution on `rizzdb_exec::storage::Storage`.
- Route SQL `SELECT <col>, COUNT(*) FROM t WHERE ... GROUP BY <col>` and
  `SELECT <json>->>'path', COUNT(*) FROM t WHERE ... GROUP BY <json>->>'path'` through bitmap /
  JSON-bitmap intersection whenever predicates and the grouping key are covered by bitmap,
  JSON-bitmap, ordered, or FTS candidate sets (preserving exact MVCC snapshot visibility, overlay
  mutations/tombstones, `NULL` groups, and fallback when uncovered).
- Support exact `COUNT(*)` directly from `Read::Bitmap` when residual predicates are empty, enable
  banded bitmap predicates (`BANDS(...)`) in `access.rs` (e.g., range filters on `price_cents` or
  `stock`), and eliminate full JSON reconstruction/re-parsing on `Read::Bitmap`/`Read::Index`/
  `Read::Rows` when shredded JSON subcolumns are available.
- Verify with PG 19 differential, MVCC concurrent-write/overlay, and `pgwire` tests.

## Outcome

- Added exact MVCC live row count (`Txn::try_table_live_count`), exact SQL JSON-path `GROUP BY`
  counts (`Txn::json_bitmap_sql_group_counts` using `coerce_shredded_scalar` / `json_extract_typed`
  and `JsonBitmapSnapshot::path_has_float` guard), and filtered ordered-index extremes
  (`Txn::index_extreme_within` with sparse/capped `rows_by_id` fallback), exposed via
  `rizzdb_exec::storage::Storage` and forwarded through `CatalogStorage`.
- Routed SQL `SELECT COUNT(*)`, exact `Read::Bitmap` counts, `BANDS(...)` range `COUNT(*)`
  (interior bands from bitmaps, at most 2 edge bands fetched), filtered ordered-index `MIN`/`MAX`,
  and single-key scalar/JSON-path `GROUP BY ... COUNT(*)` through the unified bitmap/JSON-bitmap
  layer (`BitmapLiveCount`, `BandedBitmapCount`, `BitmapFacetAggregate`, `JsonBitmapFacetAggregate`).
- Fixed bare `COUNT(*)` dummy literal in `crates/rizzdb-exec/src/aggregate.rs` from
  `TypedExpr::Literal(Value::Null, ExprType::Null)` to typed `Int64(0)` so fallback full-scan
  `COUNT(*)` compiles as `Const` instead of per-row `Fallback`.
- Added differential parity + MVCC overlay/snapshot tests in
  `crates/rizzdb-query/tests/fast/sql/json_facets.rs` and a `pgwire` test in
  `crates/rizzdb-server/tests/suite/pgwire_basic.rs`.
- Verified with `scripts/check-closeout.py --pre-push` (20/20 passed) and local release 10k
  `catalog_bench.py` (`count_all` 0.01 ms, `count_scalar_bitmap` 0.09 ms, `count_banded_stock`
  0.22 ms, `count_banded_amount` 0.17 ms, `facet_scalar_*` 0.03–0.06 ms, `facet_json_*`
  0.06–0.07 ms, `facet_minmax_filtered` 0.09 ms, 100% SHA-256 parity).

