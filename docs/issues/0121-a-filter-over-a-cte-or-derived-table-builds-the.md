---
id: ISS-0121
title: "A filter over a CTE or derived table builds the whole inner result as a table of rows"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0050
created: 2026-12-05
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
