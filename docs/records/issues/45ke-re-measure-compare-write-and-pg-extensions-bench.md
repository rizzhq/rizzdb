---
id: IS-45ke
title: "Re-measure compare-write and pg_extensions_bench after IS-rnb6 and IS-8b42"
status: done
priority: P2
depends: []
created: 2026-12-25
closed: 2026-12-25
---

# IS-45ke — Re-measure compare-write and pg_extensions_bench after IS-rnb6 and IS-8b42

## Goal

Re-measure GCE `compare-write` (`c3-standard-4-lssd`) and 5-way Docker `pg_extensions_bench`
(`rizzdb`, `pg19`, `paradedb`, `pg_duckdb`, `pg_mooncake`) after landing `IS-rnb6` (flat bulk
`INSERT VALUES` AST limit fix) and `IS-8b42` (vectorized `Int16`/`Int32` bulk decode/aggregation
and `O(N)` FTS BM25 tie late materialization), and record the updated numbers in
`docs/records/experiments/`.

## References

- `n/a` (benchmark re-measurement and record update only; engine changes already verified in `IS-rnb6` and `IS-8b42`).

## Outcome

Re-measured both suites on commit `bbe8b45` (containing `IS-rnb6` `5405fb9` and `IS-8b42` `c23f7cb`):

1. **GCE `compare-write` (run `51852782294`, `compare-write-20261225-bbe8b45-1`, `status=ok`, 19m 24s):**
   Recorded in [`is-45ke-compare-results.md`](../experiments/is-45ke-compare-results.md).
   - **34/34 `rows agree: yes`** across all Scan (19), Serving (8), and Write (7) queries on both
     NVMe and `pd-balanced`, including `insert 5000 rows in one statement` (`61.04 ms` NVMe vs
     DuckDB `2.0.1` `605 ms` and SQLite `150 ms`).
   - Major `rizzdb-column` scan/mixed recoveries vs `IS-nw6x`: `sum of three columns` `371 → 10.19 ms`
     (**36.4×**), `count distinct` `53.98 → 4.44 ms` (**12.2×**, beats DuckDB `5.27 ms`),
     `group by 10 integers` `49.20 → 5.75 ms` (**8.6×**), `join to 1000 rows, group`
     `56.77 → 7.04 ms` (**8.1×**, #1 of 5), `mixed: group by 10 ints beside ins` `51.39 → 6.82 ms`
     (**7.5×**, #1 of 5), `group by two keys` `87.28 → 14.62 ms` (**6.0×**), `sum of one column`
     `14.46 → 3.08 ms` (**4.7×**).
2. **5-way Docker `pg_extensions_bench` (400k rows, 2 vCPU / 2 GiB RAM, `all_agreed = true`, `all_ok = true`):**
   Recorded in Section 8 of [`pg-extensions-eval.md`](../experiments/pg-extensions-eval.md).
   - Major RizzDB recoveries vs `IS-nw6x`: `fts_broad_bm25` `15.405 → 2.506 ms` (**6.1×**),
     `fts_typo_bm25` `3.120 → 1.592 ms` (**2.0×**, #1 ahead of ParadeDB `1.963 ms`),
     `htap_revenue_by_cat` `35.103 → 13.553 ms` (**2.6×**), `htap_weekly_funnel` `16.536 → 7.595 ms`
     (**2.2×**), `htap_top_products` `89.683 → 34.046 ms` (**2.6×**), `htap_join_cat_rev`
     `53.288 → 36.504 ms` (**1.5×**), `mixed (4w) htap` `39.889 → 15.224 ms` (**2.6×**),
     peak container RAM `41.7 MiB` (4.9–8.9× below PG containers).

