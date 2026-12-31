# ADR-0094 — SQL window functions and aggregate FILTER clauses

- **Status:** accepted
- **Created:** 2026-12-20
- **Amends:** [ADR-0069](0069-one-bound-aggregate-plan-for-grouped-selects.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)
- **Amended by:** [ADR-0108](0108-bounded-cte-dag-streaming-spilling-window-and.md), [ADR-0127](0127-native-interval-and-time-types.md)
- **Related:** [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)

## Context

Analytical SQL queries, ORMs (SQLAlchemy `WindowFunctionTest`), and `pg_regress` expect SQL
standard window functions (`OVER (...)`, named `WINDOW` clauses, `ROWS`/`RANGE`/`GROUPS` frames)
and aggregate `FILTER (WHERE ...)` clauses. The binder and executor must preserve PostgreSQL's
clause ordering (`FROM`/`JOIN` -> `WHERE` -> `GROUP BY`/`HAVING` -> window evaluation ->
`SELECT`/`DISTINCT` -> `ORDER BY`/`LIMIT`/`OFFSET`), enforce placement restrictions, and meter
window buffering through `MemoryManager` with cooperative cancellation ([ADR-0080](0080-explicit-query-context-one-memory-reservation.md)).

## Decision

1. **AST and typed IR (`rizzdb-sql`):**
   - `SqlExpr::Window(Box<SqlWindowCall>)` (boxed to preserve small debug stack frames) and
     `SelectStmt.windows: Vec<(String, SqlWindowSpec)>` represent inline `OVER (...)` and named
     `WINDOW` definitions with inheritance and cycle detection.
   - `TypedExpr::Agg` gains `filter: Option<Box<TypedExpr>>` (validated boolean), and
     `TypedExpr::Window { func, args, filter, over, ty }` binds `ROW_NUMBER`, `RANK`, `DENSE_RANK`,
     `PERCENT_RANK`, `CUME_DIST`, `NTILE`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`,
     `NTH_VALUE`, and windowed aggregates (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`).
   - Placement rules reject window functions in `WHERE`, `GROUP BY`, `HAVING`, `JOIN ON`, and
     nested inside another window function or aggregate argument. Frame validation enforces
     PostgreSQL's single-`ORDER BY` rule for `RANGE` offsets, `ORDER BY` requirement for `GROUPS`,
     and `INTERVAL` offsets for `DATE`/`TIMESTAMP` `RANGE` frames (including binary OID 1186 wire
     parameter decoding in `rizzdb-server`).
2. **Execution (`rizzdb-exec`):**
   - `Aggregate` evaluates optional `FILTER` predicates before updating accumulator state across
     in-memory, `SpillAgg`, and `SortedSpillAgg` paths (bypassing unfiltered index/kernel
     fast-paths when any aggregate carries a filter).
   - `Source::Window` sits directly above either the base scan/join/filter source or an inner
     `Aggregate`+`HAVING` source, replacing each `TypedExpr::Window` in outer projections,
     `DISTINCT`, and `ORDER BY` with synthetic column slots.
   - Window calls sharing identical `(partition_by, order_by)` execute in one sort pass; rows are
     emitted in the final window sort order (matching PostgreSQL `WindowAgg` when no outer
     `ORDER BY` is present). Whole-partition and running-prefix frames use `O(m)` fast paths;
     general `ROWS`/`RANGE`/`GROUPS` frames support numeric and `DATE`/`TIMESTAMP` `INTERVAL`
     bounds. All buffered input/key/result memory is charged via `Reservation` with periodic
     `check_cancel()`.

## Alternatives considered

- **Lower windows in `rizzdb-query` via AST rewrites or self-joins:** Cannot express general
  `ROWS`/`RANGE`/`GROUPS` frames, multi-window orders, or post-`GROUP BY` windows without severe
  complexity and quadratic plans.
- **Immediate external disk spill for `Window`:** Deferred initially; `Window` strictly enforces
  `MemoryManager` reservations so oversized partitions fail cleanly with `MemoryBudgetExceeded`
  instead of unbounded heap growth.

## Consequences

- Window queries compose seamlessly with joins, `GROUP BY`/`HAVING`, CTEs, derived tables, set
  operations, `DISTINCT`, `ORDER BY`, `LIMIT`/`OFFSET`, and `EXPLAIN`.
- Future work (frame `EXCLUDE` clauses, `RESPECT`/`IGNORE NULLS`, or disk-spilling partition
  buffers) extends `BoundWindowSpec` and `window.rs` without changing the IR boundary.

## Amendments

### 2026-12-23 — [ADR-0108](0108-bounded-cte-dag-streaming-spilling-window-and.md)

Upgrades `Source::Window` from full-input RAM buffering and `O(m^2)` frames to streaming/spilling `WindowSpecStream` with `O(m)` sliding frames.

### 2026-12-30 — [ADR-0127](0127-native-interval-and-time-types.md)

Replaces ad-hoc interval string parsing in window `RANGE` frame offsets with native `DataType::Interval` and `DataType::Time` values.
