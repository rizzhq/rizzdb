---
id: IS-6tta
title: "Two-phase late materialization for Top-N and adaptive max_walk fallback for Read::Stop"
status: done
priority: P1
depends: []
created: 2026-12-24
closed: 2026-12-24
---

# IS-6tta — Two-phase late materialization for Top-N and adaptive max_walk fallback for Read::Stop

## Goal

Wide-row single-table Top-N queries (`SELECT id, sku, name, description, attrs, ... WHERE ... ORDER BY price_cents DESC LIMIT 20`, including full-text search queries with non-BM25 `ORDER BY` and `bm25(...)` in `SELECT`) previously fetched every projected payload column, decoded JSON projections, and computed BM25 scores for all matching rows before sorting and discarding 99.9% of them. In addition, un-prefiltered `Read::Stop` scans (`WHERE price_cents BETWEEN ... ORDER BY rating_tenths DESC LIMIT 20`) had `max_walk = None`, causing full ordered-index walks on sparse or empty range correlation cliffs even when a selective range index existed.

Implement two-phase late materialization for bounded Top-N queries, restrict FTS BM25 decoration on `Read::Stop` to the returned page, and add adaptive `max_walk` fallback to the best non-stop access path for un-prefiltered and bitmap-prefiltered `Read::Stop`.

## References

- `refs/tantivy/src/collector/sort_key_top_collector.rs` (`TopBySortKeyCollector`) and `refs/tantivy/src/collector/sort_key/sort_key_computer.rs`: collecting only sort keys and doc IDs into a bounded Top-N collector before fetching stored document payloads for the winning hits.
- `refs/duckdb/src/optimizer/late_materialization.cpp`: two-phase Top-N late materialization splitting filter/sort key scan from row-ID payload lookup for the winning rows.
- `refs/lucene/lucene/core/src/java/org/apache/lucene/search/comparators/NumericComparator.java` and `refs/cockroach/pkg/sql/opt/xform/coster.go`: bounded sort-key Top-N selection and limit-aware access-path costing / fallback.

## Behavior

- `SelectPlan::try_run_late_top_n` runs two-phase late materialization for single-table bounded Top-N (`!distinct`, `!sort.is_empty()`, `0 < offset + limit <= 4096`, no volatile/subquery outputs):
  - Phase 1 scans only the minimal columns (and minimal JSON projections) needed for the active residual filter and `ORDER BY` keys into a bounded max-heap of `(sort_keys, seq, RowId)`, preserving exact tie-breaking (`seq`) and `NULLS FIRST/LAST` semantics and falling back cleanly to spilling `Sorted` if memory reservation refuses.
  - Phase 2 fetches full projected columns, JSON projections, and FTS columns (`fts::decorate_batch`) strictly for the `<= limit` winning `RowId`s after `OFFSET`.
  - When `choose_with_base` selects `Read::Stop` for an FTS query sorted by a non-BM25 column, `stop_read` runs first and `fts::decorate_batch` scores only the returned `<= k` rows instead of all FTS matches.
- `access::Stop` carries `fallback: Option<Box<Read>>` populated with the cheapest non-stop access path (`Read::Index`, `Read::Bitmap`, etc.) in `choose_with_base`. `stop_read` sets `max_walk = Some(n * 32.max(4096))` for un-prefiltered `Read::Stop` and `Some(n * 64.max(65536))` for `Prefilter::Bitmap`; when exceeded, `SelectPlan::read_rows` executes `stop.fallback` instead of blindly scanning the full table.

## Tests

- SQL tests across `Row` and `Column` storage in `crates/rizzdb-query/tests/fast/sql/ordered_index.rs`:
  - `top_n_late_materialization_and_fts_bm25_decoration_parity`: wide-row Top-N late materialization with ties, `NULLS FIRST/LAST`, `OFFSET`, residual filters, uncommitted own writes, JSON payload columns, and `FTS` + `bm25()` in `SELECT` with both `Read::Stop` (`ORDER BY price DESC NULLS LAST`) and late Top-N (`ORDER BY score DESC`).
  - `read_stop_adaptive_max_walk_fallback_on_empty_and_sparse_ranges`: un-prefiltered `Read::Stop` `max_walk` fallback to `idx_prod_price` on both empty and sparse ranges (`WHERE price BETWEEN ... ORDER BY rating DESC, id DESC LIMIT k`), verifying exact parity and bounded `rows_fetched`.

## Outcome

Implemented two-phase late materialization for bounded single-table Top-N queries (`SelectPlan::try_run_late_top_n` + chunked streaming `LateMaterializeIter`), restricted FTS BM25 computation on `Read::Stop` and late Top-N to the winning page (`fts::decorate_batch`), and added adaptive `max_walk` fallback (`access::Stop::fallback`) for un-prefiltered and bitmap-prefiltered `Read::Stop` scans in `crates/rizzdb-exec/src/{access.rs,fts.rs,select.rs}`. Verified across both `Row` and `Column` storage via the new regression tests and `scripts/check-closeout.py --pre-push`.

