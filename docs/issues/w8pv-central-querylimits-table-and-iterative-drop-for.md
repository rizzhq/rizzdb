---
id: ISS-w8pv
title: "Central QueryLimits table and iterative Drop for SqlExpr and LogicalPlan"
status: done
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
adrs: [ADR-0066]
closed: 2026-12-14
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

## Behavior

- `rizzdb_sql::Limit` is the table of frontend limits (`crates/rizzdb-sql/src/limits.rs`):
  tokens, identifier bytes, parameter index, expression depth, tree height, arithmetic chain,
  AST nodes, columns, table constraints, CTEs, joins per `FROM`. Every check in the lexer,
  parser, binder, describer and SQL executor goes through `Limit::check`, and every violation
  reads "{subject} exceeds maximum {what} ({max})" as `InvalidQuery` (a table with too many
  columns is now `InvalidQuery` instead of `InvalidSchema`).
- `cargo xtask check-disallowed` (rule "query limits") rejects any `MAX_*` limit constant named
  in production code of `rizzdb-sql`, `rizzdb-query` or `rizzdb-server` outside `limits.rs`.
- `SqlExpr` drops iteratively. `SqlExpr::for_each_child_mut` and `SqlExpr::into_column` are the
  helpers code uses instead of moving fields out by pattern.
- `combine_conjuncts` exists once (`rizzdb_sql`) and builds a balanced tree; the binder's copy
  built a left-deep one.

## Tests

- `rizzdb-sql` `limits::tests::every_limit_holds_at_its_maximum_and_fails_one_past_it`: every
  `Limit` at `max` and `max + 1` from generated SQL (search for the boundary for AST nodes and
  tree height, whose units are not one token each).
- `limits::tests::subquery_nesting_counts_toward_the_expression_depth`.
- `limits::tests::a_million_node_expression_drops_on_a_small_stack` (64 KiB thread).
- xtask fixture `tests/fixtures/limits/uses.rs`.

## Outcome

Done; ADR-0066. Deviation from the goal: `LogicalPlan` keeps its derived drop. Every rewrite
pass recurses through the plan as deep as its drop would, plans are built from statements whose
joins `Limit::Joins` bounds, and a `Drop` impl would forbid the by-value field moves all
rewrite passes are written in, so an iterative drop would add churn without raising any bound.
A shared runtime depth guard for walkers was not added: the remaining unbounded-looking walkers
(`subquery/mod.rs` name resolution, `correlated.rs` type inference) carry their own small caps
and are deleted by `ISS-1mda` / `ISS-4k7w`; their input is bounded by the table.
