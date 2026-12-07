---
id: ISS-0121
title: "A filter over a CTE or derived table builds the whole inner result as a table of rows"
status: done
priority: P3
milestone: MS-0014
depends: []
split-from: ISS-0050
created: 2026-12-05
closed: 2026-12-07
---

# ISS-0121 — A filter over a CTE or derived table builds the whole inner result as a table of rows

## Goal

- After ISS-0050 a select that only passes its CTE or derived table through runs as one
  query. Any other use still builds the inner result as a table of rows (a `Row` of values
  a row) and scans it: `WITH t AS (… GROUP BY k) SELECT … FROM t WHERE n >= 12 ORDER BY s
  DESC LIMIT 10` over 100k groups takes 58 ms against 46 for the grouping itself
  (2026-12-05, the comparison's data); a join against a large CTE pays the same.
- When closed: the inner result is kept as the batches it was computed in (no row a row),
  or an outer filter over a grouped inner select runs as its HAVING; figures before and
  after for a filter and a join over a CTE of 100k rows.

## Outcome

- **Columnar `VirtualTable` (`crates/rizzdb-query/src/sql/subquery.rs`):**
  - Replaced `VirtualTable::rows: Vec<(RowId, Row)>` (which materialized every CTE/derived row via `ResultSet::to_rows()` and converted back to batches on scan) with `batches: Vec<Batch>` + `row_count: usize`, consuming `ResultSet::into_batches()` / `ResultBatch::into_columns()` directly with zero row-by-row allocation and charging exact columnar batch bytes (`budget::columns_bytes`).
  - Set `VirtualTable` `TableDef.storage` to `TableStorage::Column` and implemented columnar `Reader::rows`, `Reader::table_columns`, `Reader::table_columns_filtered` (applying `ValueRange` and `TextFilter` pushdown directly on batch columns and gathering only needed columns), and `Reader::fetch_rows_columns` directly over `vt.batches` (`Reader::scan` converts lazily only if called).
- **Filter pushdown in `pass_through` (`crates/rizzdb-query/src/sql/subquery.rs`):**
  - Extended `pass_through` to fold an outer `WHERE` over a single non-`DISTINCT`, non-limited CTE or derived table directly into the inner query: into `query.having` (rewriting outer column refs to their inner `SelectItem::Column`, `SelectItem::Agg`, or subquery-free `SelectItem::Expr`) when the inner query is grouped, and into `query.filter` (for plain `SelectItem::Column` refs only, preserving expression evaluation safety) when ungrouped. Also supports `SELECT *` with outer `WHERE` and `ORDER BY` on inner columns omitted from the outer `SELECT` list.
- **Measured before / after (release `rizzdb-server` over pgwire, 200k facts → ~100k groups, 1k `dim`, median of 11 passes):**
  - Direct grouped baseline (`SELECT k, COUNT(*) AS n, SUM(amt) AS s FROM facts GROUP BY k HAVING COUNT(*) >= 12 ORDER BY s DESC LIMIT 10`): **89.514 ms → 84.673 ms**
  - Grouped CTE + outer `WHERE` + `ORDER BY LIMIT` (`WITH t AS (... GROUP BY k) SELECT k, n, s FROM t WHERE n >= 12 ORDER BY s DESC LIMIT 10`): **116.109 ms → 83.133 ms** (**−33.0 ms**, 100 % of CTE overhead eliminated; matches direct query)
  - Grouped derived table + outer `WHERE` + `ORDER BY LIMIT`: **116.239 ms → 83.012 ms** (**−33.2 ms**, matches direct query)
  - Plain 100k-row CTE + outer `WHERE` + `ORDER BY LIMIT`: **71.515 ms → 37.060 ms** (**1.93× faster**)
  - Join against 100k-group CTE (`WITH t AS (... GROUP BY k) SELECT t.k, d.label, t.n, t.s FROM t JOIN dim d ON t.k = d.k ORDER BY t.s DESC LIMIT 10`, materialized columnar `VirtualTable`): **118.754 ms → 85.554 ms** (**−33.2 ms**, < 0.9 ms above grouping alone)
- **Tests:** Added `cte_and_derived_filter_pushdown_and_columnar_materialization` in `crates/rizzdb-query/tests/sql.rs` covering grouped `WHERE -> HAVING` pushdown, CTE column renames, derived tables, `SELECT *`, `ORDER BY` on non-projected inner columns, ungrouped `WHERE` pushdown with division-by-zero expression safety fallback, columnar `JOIN`, and `DISTINCT`/`LIMIT` + `LIKE` pushdown on `VirtualTable`.

