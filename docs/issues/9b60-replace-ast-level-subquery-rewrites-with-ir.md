---
id: ISS-9b60
title: "Replace AST-level subquery rewrites with IR decorrelation and split SQL execution monoliths"
status: planned
priority: P1
milestone: MS-0029
depends: [ISS-17np]
created: 2026-12-13
---

# ISS-9b60 — Replace AST-level subquery rewrites with IR decorrelation and split SQL execution monoliths

## Goal

In `MS-0028`, `crates/rizzdb-query/src/sql/subquery.rs` (4,889 LOC, 14 commits),
`expr_eval.rs` (6,426 LOC, 15 commits), and `sql/mod.rs` (5,061 LOC, 19 commits) generated the
largest share of silent wrong-result P0s — especially around AST string rewrites (`__corr_N`
synthetic columns, derived-table alias shadowing, `JOIN ON` predicate lifting, and `UNION` /
`GROUP BY` / `HAVING` routing).

Move subquery unnesting and query execution onto the typed bound IR from `ISS-17np`:

- Replace AST-level string rewriting for correlated subqueries, derived tables, CTEs, and set
  operations with algebraic IR decorrelation over `SlotId`-bound plans
  (`refs/datafusion/datafusion/optimizer/src/decorrelate.rs` and
  `refs/duckdb/src/planner/subquery/flatten_dependent_join.cpp`).
- Unify scalar/aggregate/join execution under one expression evaluator (vectorized fast-path
  with row-level fallback sharing identical typed IR semantics) and split `expr_eval.rs`,
  `subquery.rs`, and `sql/mod.rs` into focused, single-responsibility modules.
- Preserve 100% pass rate on all `pg_regress`, live PG 16, ORM, SQLancer, and SLT suites.
