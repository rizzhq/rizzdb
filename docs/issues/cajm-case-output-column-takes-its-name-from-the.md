---
id: ISS-cajm
title: "CASE output column takes its name from the branches as PostgreSQL does"
status: done
priority: P1
milestone: MS-0034
depends: []
created: 2026-12-15
closed: 2026-12-20
---

# ISS-cajm — CASE output column takes its name from the branches as PostgreSQL does

## Goal

Review `docs/reviews/2026-12-15-claude.md` finding 10: `SELECT id, CASE ... ELSE id END FROM f
ORDER BY id` — PostgreSQL names the CASE column `id` (from its last branch) and rejects the
`ORDER BY` as ambiguous; RizzDB names it `case` and returns rows. When it closes, the output
name follows PostgreSQL's rule and the ambiguity is reported.

## Outcome

- Implemented PostgreSQL `FigureColname` default output naming (`figure_col_name` in
  `crates/rizzdb-sql/src/ir.rs`) for unaliased `SELECT` and `RETURNING` projections (`row_bind.rs`):
  `CASE` derives a strong name from its `ELSE` expression (else weak `"case"`), `CAST` derives a
  strong name from its inner expression (else weak target short type name), SQL aggregates use bare
  function names (`count`, `sum`, `avg`, `min`, `max`), scalar functions use lowercase names
  (excluding internal operator-synthesized functions which yield `"?column?"`), `EXISTS`/`ARRAY`/
  subscripts/scalar subqueries match PostgreSQL 19, and arbitrary expressions default to
  `"?column?"`.
- Mapped ambiguous column and `ORDER BY` errors (`InvalidQuery` containing `"ambiguous"`) to
  PostgreSQL SQLSTATE `42702` in `crates/rizzdb-server/src/wire.rs`.
- Added unit/integration tests in `crates/rizzdb-query/tests/fast/sql/scope_table.rs` and
  `crates/rizzdb-server/src/wire.rs`, updated existing tests asserting legacy `expr_0`/`sum(x)`
  SQL output names, and added live PostgreSQL 19 differential coverage in
  `tests/pg_regress/case.sql`.
