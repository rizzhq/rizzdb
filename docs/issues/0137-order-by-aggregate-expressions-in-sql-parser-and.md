---
id: ISS-0137
title: "ORDER BY aggregate expressions in SQL parser and binder"
status: done
priority: P2
milestone: MS-0014
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0137 — ORDER BY aggregate expressions in SQL parser and binder

## Goal

- Standard OLAP queries such as `SELECT grp, SUM(amount) FROM facts GROUP BY grp ORDER BY
  SUM(amount) DESC LIMIT 20` fail with `invalid query: unexpected trailing token Some(LParen)`
  because `crates/rizzdb-query/src/sql/parser.rs` (`ORDER BY`) parses only a column reference or
  alias (`parse_col_ref`), not aggregate or general expressions (caught in Probe C of
  [perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)).
- When closed: `ORDER BY` accepts aggregate expressions (both matching a projected aggregate and
  unprojected aggregates) and ordinal positions, verified against SQLite/DuckDB differentials.

## Outcome

- Extended SQL `ORDER BY` AST and parser (`crates/rizzdb-query/src/sql/parser.rs`) with
  `OrderTarget::{Col, Ordinal, Agg, Expr}`, parsing general expressions and classifying column
  references/aliases, 1-based ordinal positions (rejecting `< 1`), column/`*` aggregates, and
  compound scalar/aggregate expressions (`SUM(price) / COUNT(*)`, `ABS(price - 50)`).
- Updated SQL binder and planner (`crates/rizzdb-query/src/sql/binder.rs`, `plan.rs`):
  - Projected aggregates in `ORDER BY` (e.g. `SELECT grp, SUM(amount) FROM facts GROUP BY grp
    ORDER BY SUM(amount) DESC LIMIT 20`) reuse the projected aggregate column directly on the
    fast physical `Aggregate + Sort + Limit` top-K path with zero extra projection overhead.
  - Unprojected aggregates and unprojected `GROUP BY` columns in `ORDER BY` append the needed
    aggregate to `LogicalPlan::Aggregate`, sort and limit before the final `LogicalPlan::Project`,
    and `plan_logical` delegates post-aggregate `Project` to `execute_logical`.
  - 1-based ordinals (`ORDER BY 2 DESC, 1 ASC`) resolve against the select list with range and
    orderability (`Json`) checks.
- Updated `expr_eval.rs`, `subquery.rs`, and `sql/mod.rs` (`max_param_in_select`, `subst_select`,
  `analyze_pk_range`) to handle all `OrderTarget` variants, including compound aggregate/scalar
  `ORDER BY` expressions and CTE/subquery materialization.
- Verification: added 8 new `ORDER BY` aggregate/unprojected/ordinal/expression queries to
  `sql_differential_against_sqlite` (`crates/rizzdb-query/tests/sqllogictest.rs`, exact match
  against SQLite 3) and `order_by_aggregates_ordinals_and_expressions` across row and column
  storage (`crates/rizzdb-query/tests/sql.rs`); all workspace pre-push gates passed.
