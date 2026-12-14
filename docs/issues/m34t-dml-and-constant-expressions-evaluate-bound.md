---
id: ISS-m34t
title: "DML and constant expressions evaluate bound plans"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-gkw3]
created: 2026-12-14
closed: 2026-12-14
---

# ISS-m34t — DML and constant expressions evaluate bound plans

## Goal

After ISS-gkw3, `SELECT` expressions run as bound, coerced `TypedExpr`s, but DML and a few
constant evaluations still go through the `SqlExpr` interpreter:
- `INSERT ... VALUES` and `DEFAULT` expressions (`eval_no_row_expr`);
- `UPDATE ... SET` expressions and `CHECK` constraints over the target row
  (`eval_table_row_sql_expr`);
- `ON CONFLICT DO UPDATE` assignments and its `WHERE` over the existing and `EXCLUDED` rows
  (`eval_conflict_row_sql_expr`);
- `generate_series` arguments in the subquery path.

They do not apply the branch coercions `SELECT` applies. For example, `UPDATE t SET x =
CASE WHEN true THEN 1 ELSE 1.5 END / 2` divides integers where the same `SELECT` divides
decimals. Each statement re-resolves column names per row.

When the issue closes, these expressions bind once per statement against the target table's
scope (with `EXCLUDED` as a second qualifier for `ON CONFLICT`) and evaluate through
`eval_typed_expr`. They follow the same coercion and error rules as `SELECT`, and none of them
calls the `SqlExpr` interpreter.

## Outcome

- New `sql/row_expr.rs`: `RowExpr` binds an expression once per statement against a
  `RowScope` — `Constant`, `Table(def)`, or `Conflict(def)` — through the strict binder
  (`rizzdb_sql::bind_expr_in_scope`, new) and `TypeCoercer`, and evaluates it with
  `eval_typed_expr`. The scope holds only the columns the expression reads; `EXCLUDED` columns
  are pushed as a natural-shadowed join item, so an unqualified name is the existing row's.
- Every DML site uses it: `DEFAULT` and `CHECK` (bound in `CompiledTableConstraints::compile`),
  `INSERT ... VALUES` expressions, `UPDATE SET`, `RETURNING`, `ON CONFLICT DO UPDATE SET` and
  its `WHERE`, `LIMIT`/`OFFSET` expressions, and `generate_series` arguments.
  `eval_no_row_expr`, `eval_table_row_sql_expr` and `eval_conflict_row_sql_expr` are deleted.
  The `SqlExpr` interpreter keeps three callers, none in DML: the `expr_eval/scan.rs` row loop,
  the FTS top-k tie-break keys in `fts_pushdown.rs`, and `correlated.rs`. ISS-4k7w now lists
  them so the interpreter is deleted with the AST substitution.
- Error wording is kept: the column and qualifier checks run before binding with the previous
  messages.
- Regression test `dml_expressions_bind_and_coerce_like_select` (fails on the previous build):
  `CASE WHEN … THEN 1 ELSE 1.5 END / 2` yields `0.5` in `DEFAULT`, `CHECK`, `VALUES`,
  `UPDATE SET`, `ON CONFLICT` (with `EXCLUDED` and `WHERE`) and `RETURNING`, as in `SELECT`.
- Performance: same-host alternating A/B (3 rounds, 200k-row table) on `UPDATE … SET` with
  arithmetic and `CASE` over 20k rows, `RETURNING` over 5k rows, single-row `UPDATE`,
  `ON CONFLICT DO UPDATE` and `INSERT VALUES` expressions: every median inside run-to-run noise
  (write path dominates). Plain literal `VALUES` skip binding.
