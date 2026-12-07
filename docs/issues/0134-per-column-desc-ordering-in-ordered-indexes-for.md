---
id: ISS-0134
title: "Per-column DESC ordering in ordered indexes for mixed-direction ORDER BY LIMIT pushdown"
status: planned
priority: P1
milestone: MS-0014
depends: []
created: 2026-12-07
---

# ISS-0134 — Per-column DESC ordering in ordered indexes for mixed-direction ORDER BY LIMIT pushdown

## Goal

- In the 2026-12-07 audit ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md), Probe B)
  and MS-0013 (`eshop-crossdb-results.md`), `catalog_filter` (`WHERE category_id = $1 AND brand = $2
  AND in_stock = 1 ORDER BY rating DESC, id ASC LIMIT 20`) takes `1.38 ms` on RizzDB vs `0.38 ms`
  on PostgreSQL 16 (3.7× slower) and `0.79 ms` on MySQL 8.4 (1.8× slower).
- Root cause: `crates/rizzdb-query/src/plan.rs` (`keep_of`) rejects mixed `ASC`/`DESC` sort orders
  (`order.iter().any(|(_, o)| *o != first)`), returning `IndexKeep::All` because ordered index
  definitions cannot encode per-column `DESC` keys (bitwise-inverted sort bytes).
- Reference: `refs/mysql/sql/range_optimizer/range_optimizer.cc`, `refs/postgres/src/backend/access/nbtree/`.
- When closed: `CREATE INDEX ... USING ORDERED (col1 ASC, col2 DESC, ...)` stores per-column sort
  direction in index metadata and key encoding; `keep_of` pushes down matching forward or fully
  inverted mixed-direction `ORDER BY ... LIMIT` scans; `catalog_filter` reaches PostgreSQL parity.
