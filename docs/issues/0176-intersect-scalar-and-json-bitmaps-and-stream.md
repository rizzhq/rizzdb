---
id: ISS-0176
title: "Intersect scalar and JSON bitmaps and stream chunked LIMIT in JsonSubcolPlan"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-0176 — Intersect scalar and JSON bitmaps and stream chunked LIMIT in JsonSubcolPlan

## Goal

When a single-table SQL query combines scalar indexed predicates (`WHERE category_id = 1 AND brand = 'NordTech'`) with a dynamic JSON path predicate (`AND specs->>'ram' = '64 GB'`) on a table that has both scalar bitmap indexes and an `IndexKind::JsonBitmap` index, `try_plan_json_subcol_scan` unconditionally defers to the scalar `BitmapScan` and discards the `JsonBitmap` index. Furthermore, `JsonSubcolPlan::open_batches` always fetches the full JSON column even when all JSON filters on that column were already answered exactly by `json_bitmap_eval`, materializes all candidate rows in a single batch, and `exec_scan_with_json_pushdown` does not stop early on unordered `LIMIT`. Finally, `exec_agg_with_json_pushdown` re-resolves column/JSON projection names and allocates a fresh `Vec<Value>` group key per row in its hot loop.

In the 1M-product JSON-specs `rizzdb-demo-shop` trace:
- `SELECT id, name, price_cents FROM products WHERE category_id = 1 AND brand = 'NordTech' AND specs->>'ram' = '64 GB' LIMIT 25` fetches `32,528` rows (including full `specs` JSON blobs, `41.4 MiB`) and takes `575 ms` cold / `471 ms` warm.
- `SELECT specs->>'processor', specs->>'ram', COUNT(*), AVG(price_cents)/100.0 FROM products WHERE category_id = 1 GROUP BY specs->>'processor', specs->>'ram' ORDER BY models DESC LIMIT 15` spends `~100 ms` in per-row expression/key overhead (`other`) out of `365 ms` total.

When this issue closes:
- `try_plan_json_subcol_scan` intersects live scalar `BitmapScan` candidates (`Reader::try_facet_matched_rows`) with live `JsonBitmap` candidates (`Reader::json_bitmap_eval`) instead of throwing away the `JsonBitmap` index, while falling back cleanly to scalar `BitmapScan` when no `JsonBitmap` index applies or when uncommitted writes make scalar `BitmapScan` cheaper.
- `JsonSubcolPlan::open_batches` skips fetching and re-evaluating JSON columns whose `json_filters` were already answered exactly by `json_bitmap_eval` (unless needed for output/projections), and streams `JsonBitmap` candidates lazily in bounded chunks (`<= 4096` rows).
- `exec_scan_with_json_pushdown` short-circuits batch iteration as soon as `offset + limit` rows are produced when there is no `ORDER BY` or `DISTINCT`.
- `exec_agg_with_json_pushdown` pre-resolves direct batch-column group/aggregate slots and reuses a scratch key buffer per row.

## Behavior

- **`crates/rizzdb-query/src/sql/json_pushdown.rs`:**
  - When probing `pushable_filter` yields `Scan::Bitmap { estimate, .. }`, retain the `BitmapScan` instead of returning `None` immediately.
  - Evaluate any live `JsonBitmap` indexes for `json_filters` and record covered JSON columns in `json_bitmap_covered_cols`.
  - When a `JsonBitmap` candidate set exists and a scalar `BitmapScan` was found, call `reader.try_facet_matched_rows(&sbs.as_request())` and intersect (`and`) the two roaring candidate sets. If no `JsonBitmap` index applies (for non-aggregate queries), return `None` to defer to the scalar `BitmapScan` as before. If `try_facet_matched_rows` returns `None` (e.g. uncommitted writes on the table) and the scalar bitmap estimate is smaller than the JSON bitmap cardinality, defer to the scalar `BitmapScan`; otherwise keep the exact JSON bitmap candidates (which already overlay uncommitted writes) and evaluate scalar filters on fetched rows.
  - In `open_batches(reader, limit_hint)`, omit `jf.column` from `fetch_cols` and from per-row rechecks whenever `json_bitmap_covered_cols.contains(&jf.column)` (and the column is not otherwise needed). Stream candidates lazily via a chunked iterator (`chunk_size` starting near `limit_hint` clamped to `32..=4096`, doubling up to `4096`).
- **`crates/rizzdb-query/src/sql/expr_eval.rs`:**
  - In `exec_scan_with_json_pushdown`, compute `early_stop_at = (!eval_order_keys && !select.distinct).then(|| select.limit.map(|l| select.offset.unwrap_or(0).saturating_add(l))).flatten()`, pass it to `plan.open_batches(reader, early_stop_at)`, return immediately for `Some(0)`, and break once `out_rows.len() >= stop_at`.
  - In `exec_agg_with_json_pushdown`, pre-resolve direct `BatchCol(usize)` slots for `effective_group_by` and `aggs`, and reuse a scratch `Vec<Value>` group key buffer across rows.

## Tests

- SQL integration tests in `crates/rizzdb-query/tests/sql.rs` (synthetic non-demo schemas, `row` and `column` storage):
  - Scalar `Bitmap` + `JsonBitmap` intersection with `LIMIT` and `OFFSET` (no `ORDER BY`) chooses `JsonBitmapScan`, fetches bounded chunks (far fewer rows than either bitmap alone), and matches brute-force results exactly.
  - Scalar `Bitmap` + `JsonBitmap` intersection with `ORDER BY` and with `GROUP BY` matches brute-force results and skips unnecessary JSON fetches.
  - Disjoint scalar + JSON filters return 0 rows with 0 rows fetched.
  - Uncommitted transaction `INSERT`/`UPDATE`/`DELETE` overlay on both scalar and JSON columns returns exact results.
  - Existing JSON bitmap/shredded/path tests (`sql_json_bitmap_scan_vs_table_columns_scan`, `json_shredded_subcolumn_pushdown_zone_pruning_and_overlay`, `json_path_operators_typed_extractors_cast_and_expr_group_by`) continue to pass unchanged.
  - Live 1M-product `rizzdb-demo-shop` re-measurement verifying `sql-json-filter-limit` drops from `~470–575 ms` to `< 5 ms`.

## Outcome

Implemented scalar+JSON bitmap intersection, answered JSON column fetch skipping, chunked `JsonBitmapScan` streaming with unordered `LIMIT` early-stop, and direct-slot JSON aggregate evaluation:

- **`crates/rizzdb-query/src/sql/json_pushdown.rs`:**
  - Retained scalar `Scan::Bitmap` during `pushable_filter` probing instead of discarding live `JsonBitmap` indexes, intersecting scalar bitmap candidates (`Reader::try_facet_matched_rows`) with `JsonBitmap` candidates (`Reader::json_bitmap_eval`) and deferring cleanly back to scalar `BitmapScan` when no `JsonBitmap` applies or uncommitted writes make scalar `BitmapScan` smaller.
  - Tracked `json_bitmap_covered_cols` so JSON columns whose `json_filters` were answered exactly by `json_bitmap_eval` are neither fetched nor re-evaluated unless required by output or JSON projections.
  - Replaced single-shot `fetch_rows_columns` in `open_batches` with lazy chunked `JsonBitmapBatchIter` (growing from `limit_hint * 2` clamped to `32..=4096` up to `4096`, with a zero-column fast path for exact-bitmap `COUNT(*)`).
- **`crates/rizzdb-query/src/sql/expr_eval.rs`:**
  - Added unordered `LIMIT` + `OFFSET` early-stop in `exec_scan_with_json_pushdown` (passing `early_stop_at` to `open_batches` and breaking once `offset + limit` rows are collected).
  - Pre-resolved direct batch-column slots (`DirectSlot::BatchCol`) for `effective_group_by` and `aggs` and reused a single scratch group-key buffer across rows in `exec_agg_with_json_pushdown`.
- **`crates/rizzdb-query/tests/sql.rs`:** Added `json_and_scalar_bitmap_intersection_and_chunked_limit` across `column` and `row` storage covering scalar+JSON intersection, `LIMIT`/`OFFSET`/`LIMIT 0`, disjoint empty intersections, `ORDER BY`, `GROUP BY`, and uncommitted write overlays.

Live 1M-product JSON-specs `rizzdb-demo-shop` re-measurement:
- `sql-json-filter-limit` (`SELECT id, name, price_cents FROM products WHERE category_id = 1 AND brand = 'NordTech' AND specs->>'ram' = '64 GB' LIMIT 25`): `575.16 ms` cold / `470.93 ms` warm (`1,192 ms` baseline) → `3.43 ms` wall / `2.18 ms` DB (`168×–347×` faster).
- `sql-laptops-cpu-ram` (`GROUP BY specs->>'processor', specs->>'ram'`): `417.24 ms` / `403.96 ms` → `295.26 ms` (`~28%` faster).
- Peak RSS across full 248-request scenario: `563 MiB` → `475 MiB` (down from `952 MiB` baseline), `0` HTTP errors.

Verification: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default & `--all-features`), `scripts/records.py check`, `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci` (1515 passed), `cargo nextest run --workspace --release --profile differentials` (133 passed), `scripts/check-bench-plain.py` (13 ok), `RIZZDB_STORAGE=column` on `rizzdb-query` (176 passed). Loom tests not re-run (no edits to `rizzdb-txn`, `rizzdb-lsm`, or `rizzdb-index`).


