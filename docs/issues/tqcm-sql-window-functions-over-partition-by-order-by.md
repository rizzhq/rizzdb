---
id: ISS-tqcm
title: "SQL window functions (OVER, PARTITION BY, ORDER BY, frames)"
status: planned
priority: P2
milestone: MS-0023
depends: []
created: 2026-12-11
---

# ISS-tqcm — SQL window functions (OVER, PARTITION BY, ORDER BY, frames)

## Goal

Support standard SQL window functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, and
windowed `SUM`/`COUNT`/`AVG`/`MIN`/`MAX` with `OVER (PARTITION BY ... ORDER BY ...)` and row/range
frames) in `rizzdb-sql` and `rizzdb-query`, verified against SQLite/PostgreSQL differentials.
