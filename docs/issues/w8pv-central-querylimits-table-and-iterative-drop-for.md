---
id: ISS-w8pv
title: "Central QueryLimits table and iterative Drop for SqlExpr and LogicalPlan"
status: planned
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
---

# ISS-w8pv — Central QueryLimits table and iterative Drop for SqlExpr and LogicalPlan

## Goal

Stack overflows and quadratic blowups in the SQL frontend keep being found one construct at a
time (`PG_ARRAY` casts, height across subqueries, 2,000 CTEs, 50,000 chained `LEFT SEMI JOIN`s,
`RETURNING *, *, ...`), because limits are scattered as ad-hoc checks across `parser.rs`
(4,320 LOC), `binder.rs`, `ir.rs`, and `describe.rs`, and because `SqlExpr` and `LogicalPlan` are
recursive `Box` trees whose derived `Drop` recurses: a deep enough left-deep tree aborts the
process even after every walker is bounded.

When this issue closes:

- One `QueryLimits` table in `rizzdb-sql` (expression depth, total AST nodes, joins, CTEs,
  compound selects, columns incl. wildcard expansion, `IN`-list / `VALUES` sizes, subquery
  nesting) is the single source of every frontend bound, checked by the parser, binder, and
  plan builders through one guard type rather than per-construct `if`s (cf.
  `refs/sqlite/src/sqliteInt.h` `SQLITE_MAX_*`, and the `check_stack_depth()` discipline in
  `refs/postgres/src/backend/tcop/postgres.c`).
- `SqlExpr`, `SelectStmt`-owned subtrees, and `LogicalPlan` drop iteratively (explicit work
  stack), so drop depth is independent of tree height.
- Recursive walkers that cannot be bounded by `QueryLimits` alone are guarded by one shared depth
  guard.
- A generated-adversarial test sweeps every limit at `limit` and `limit + 1` (clean error, no
  abort) and drops a 1,000,000-node left-deep tree on a small-stack thread.
