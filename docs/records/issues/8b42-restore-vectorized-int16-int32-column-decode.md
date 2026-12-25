---
id: IS-8b42
title: "Restore vectorized Int16/Int32 column decode, aggregation, and O(N) FTS BM25 tie deduplication"
status: done
priority: P1
depends: []
created: 2026-12-25
closed: 2026-12-25
---

# IS-8b42 — Restore vectorized Int16/Int32 column decode, aggregation, and O(N) FTS BM25 tie deduplication

## Goal

`IS-nw6x` benchmark re-measurements and local `EXPLAIN ANALYZE` profiling on `facts_int` (`INT` =
`Int32`) vs `facts_big` (`BIGINT` = `Int64`) and 50k-row `products` FTS surfaced three severe
performance regressions introduced after `INT`/`SMALLINT` became distinct `DataType::Int32` /
`DataType::Int16` physical columns (`MS-0042`) and FTS tie-handling was unified:

1. **`rizzdb-lsm` bulk decoders & filtered pushdown (`encoding/decode.rs`, `encoding/select.rs`):**
   Bulk `FOR`, `Delta2`, `RleI64`, `DictI64` decoders and `select_i64` only match
   `ColumnVec::Int64`. Every `Int16`/`Int32` column falls back to the scalar per-row `decode_one`
   loop — 19× slower on `FOR` (`23.04 ms` vs `1.22 ms` for 200k rows) and 128× amplification on
   `Delta2` (re-decoding a full 128-value block per row, causing `sum of three columns` with
   `MAX(ts)` to hit `371 ms` on 1M rows).
2. **`rizzdb-exec` vectorized aggregation (`aggregator.rs`, `kernels.rs`, `distinct.rs`):**
   `Kernel`, `SparseGroups`, `DenseIntGroups`/`DensePairGroups`/`DenseIntPairGroups`, `Extremes`,
   and `Distinct` dense bitsets only match `PhysicalType::I64` / `ColumnVec::Int64`, causing
   `Int16`/`Int32` aggregations (`GROUP BY`, `SUM`/`AVG`, `MIN`/`MAX`, `COUNT(DISTINCT)`) to be
   6–14× slower than `Int64` (explaining regressions in `compare-write`, `pg-extensions-eval`
   `htap_revenue_by_cat` `10.3 -> 35.1 ms`, and `standing-table` `Q1` `23.1 -> 32.0 ms`).
3. **`rizzdb-exec` FTS Top-K with tie-breakers (`fts.rs`):**
   `fts::open` deduplicates `page` via `if !order.contains(id)` — an `O(N^2)` linear scan over all
   tied BM25 rows (`288.85 ms` of `299.83 ms` on 25k tied rows for `ORDER BY bm25() DESC, id ASC
   LIMIT 20`, explaining `fts_broad_bm25` `0.79 -> 15.41 ms` in `pg-extensions-eval`).

Fix all three cleanly across `Int16`/`Int32`/`Int64` (preserving exact `G12` range validation,
fused checks, and exact SQL overflow/NULL/tie semantics), add regression tests covering all paths,
and re-verify locally with `EXPLAIN ANALYZE` and full pre-push checks.

## References

- `refs/duckdb/src/execution/operator/aggregate/physical_hash_aggregate.cpp`
- `refs/duckdb/src/execution/operator/aggregate/physical_perfecthash_aggregate.cpp`
- `refs/datafusion/datafusion/physical-plan/src/aggregates/group_values/mod.rs`
- `refs/tantivy/src/collector/top_score_collector.rs`

## Outcome

Fixed all three regressions across `rizzdb-lsm` and `rizzdb-exec`:

1. **`rizzdb-lsm` bulk integer decoding and filtered pushdown (`crates/rizzdb-lsm/src/encoding/decode.rs`, `decode_int.rs`, `select.rs`):**
   Generalized bulk `FOR`, `Delta2`, `RleI64`, `DictI64`, `gather_for`, and `ValueChunk::select_i64` via `IntOut` (`i16`, `i32`, `i64`) so `ColumnVec::Int16` and `ColumnVec::Int32` execute on the same bulk SIMD/vectorized decode paths as `Int64` while keeping `G12` range validation and fused checks intact.
2. **`rizzdb-exec` vectorized aggregation, extremes, and distinct (`crates/rizzdb-exec/src/aggregator.rs`, `kernels.rs`, `distinct.rs`):**
   Extended `Extremes::I64` (including 4-lane SIMD scans and narrowing in `into_column`), `Distinct` dense bitsets / hash fast paths, and `Aggregator` (`Kernel`, `SparseGroups`, `DenseIntGroups`, `int_hash_group_of_whole`, `DensePairGroups`, `int_dict_hash_pair_group_of_whole`, `DenseIntPairGroups`) to `Int16` and `Int32` using reusable L1-hot per-batch widening buffers.
3. **`rizzdb-exec` FTS Top-K with tie-breakers (`crates/rizzdb-exec/src/fts.rs`, `select.rs`):**
   Replaced the `O(N^2)` `order.contains(id)` loop in `fts::open` with single-pass `O(N)` deduplication (`set.insert(id.sequence)`), and added two-phase late materialization (`rank_top_k_page` + `SelectPlan::try_late_fts_top_k_ties`) so `ORDER BY bm25() DESC, <tie_keys...> LIMIT k` fetches only tie-breaker columns for tied rows into a bounded heap and materializes full payload columns strictly for the `<= k` winners.

### Verification

- Added regression tests `int16_and_int32_bulk_decode_gather_and_select_i64` (`crates/rizzdb-lsm/src/encoding/tests/codecs_and_json.rs`) and `int16_int32_aggregates_and_fts_late_top_k_ties` (`crates/rizzdb-exec/src/tests.rs`).
- Local release `rizzdb-server` before → after benchmarks (200k-row `facts_int` `INT` vs `facts_big` `BIGINT`, and 50k-row `products` FTS with 25k tied `'pro'` matches):
  - `SUM(amount)` (`INT`): `24.90 ms` → `2.48 ms` (**10.0× faster**; `BIGINT`: `1.86 ms`)
  - `SUM(amount), SUM(qty), MAX(ts)` (`INT`): `56.46 ms` → `3.65 ms` (**15.5× faster**; `BIGINT`: `3.65 ms`)
  - `GROUP BY grp COUNT(*), SUM(amount)` (`INT`): `38.87 ms` → `3.05 ms` (**12.7× faster**; `BIGINT`: `3.15 ms`)
  - `COUNT(DISTINCT dim_id)` (`INT`): `55.76 ms` → `2.75 ms` (**20.3× faster**; `BIGINT`: `2.51 ms`)
  - `WHERE amount <= 10000` (`INT`): `0.96 ms` (matches `BIGINT`: `0.96 ms`)
  - FTS `ORDER BY bm25() DESC, id ASC LIMIT 20` (25k tied matches): `299.83 ms` → `8.31 ms` (**36× faster**; `alloc_count` `50,476` → `1,553`, `tracked_peak_bytes` `2.88 MiB` → `13 KiB`).


