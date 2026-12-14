---
id: ISS-m34t
title: "DML and constant expressions evaluate bound plans"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-gkw3]
created: 2026-12-14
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
