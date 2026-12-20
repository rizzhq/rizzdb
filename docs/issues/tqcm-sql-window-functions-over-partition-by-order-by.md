---
id: ISS-tqcm
title: "SQL window functions (OVER, PARTITION BY, ORDER BY, frames)"
status: done
priority: P2
milestone: MS-0023
depends: []
created: 2026-12-11
adrs: [ADR-0094]
closed: 2026-12-20
---

# ISS-tqcm — SQL window functions (OVER, PARTITION BY, ORDER BY, frames)

## Goal

Support standard SQL window functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, and
windowed `SUM`/`COUNT`/`AVG`/`MIN`/`MAX` with `OVER (PARTITION BY ... ORDER BY ...)` and row/range
frames) in `rizzdb-sql` and `rizzdb-query`, verified against SQLite/PostgreSQL differentials.

## Outcome

- Added full SQL window function and aggregate `FILTER (WHERE ...)` support across `rizzdb-sql`,
  `rizzdb-exec`, and `rizzdb-server` (`ADR-0094`):
  - **Parser & binder (`rizzdb-sql`):** `OVER (...)`, named `WINDOW` clauses with inheritance and
    cycle checks, `ROWS`/`RANGE`/`GROUPS` frame specifications (including `INTERVAL` literals for
    `DATE`/`TIMESTAMP` `RANGE` offsets), `FILTER (WHERE ...)` on regular and windowed aggregates,
    `LAG`/`LEAD` default type unification, and PostgreSQL placement/frame validation errors.
  - **Executor (`rizzdb-exec`):** `Window` operator supporting `ROW_NUMBER`, `RANK`, `DENSE_RANK`,
    `PERCENT_RANK`, `CUME_DIST`, `NTILE`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`,
    and windowed `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` (including over `GROUP BY` aggregates, CTEs,
    multiple window orders, `DISTINCT`, `ORDER BY`, `LIMIT`/`OFFSET`), metered through
    `MemoryManager` with cooperative `check_cancel()`; `FILTER (WHERE ...)` across in-memory and
    spilling `Aggregate` paths.
  - **Wire protocol (`rizzdb-server`):** binary PostgreSQL `interval` (OID 1186) parameter decoding
    for `RANGE` date/timestamp window frame parameters.
- **Verification:**
  - `tests/pg_regress/window.sql` (52/0) and `tests/pg_regress/aggregates.sql` (94/0, `-- @skip[planned:ISS-tqcm]` removed) pass 100% differentially against live PostgreSQL 19.0 across `row` and `column` layouts.
  - Enabled `WindowFunctionTest` (and `window_functions`/`window_range*` requirements) in `scripts/verify-orm-compat.py`: `sqlalchemy-upstream` rose from 287/0 to **292/0** (all 5 `WindowFunctionTest` cases pass including `test_window_range_dates`).
  - Added `window_operator_respects_memory_budget_and_cancellation` in `crates/rizzdb-query/tests/fast/sql/spill.rs`.

