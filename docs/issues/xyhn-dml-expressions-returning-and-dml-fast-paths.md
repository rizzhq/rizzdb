---
id: ISS-xyhn
title: "DML expressions, RETURNING and DML fast paths resolve names through the binder"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-zkp7]
split-from: ISS-hdw2
created: 2026-12-14
adrs: [ADR-0062]
closed: 2026-12-15
---

# ISS-xyhn — DML expressions, RETURNING and DML fast paths resolve names through the binder

## Goal

`dml.rs` resolves column names of the raw AST itself in four validators
(`validate_expr_restrictions`, `validate_live_row_expr`, `validate_conflict_row_expr`,
`expr_references_col`), in the `RETURNING` projection (`project_returning_rows`), and in the
UPDATE/DELETE fast paths (`single_pk_eq_literal`, `first_filter_column`). `row_expr.rs` binds
DML expressions (`SET`, `VALUES`, `ON CONFLICT`, `CHECK`, defaults) with its own copy of the
target-table and `EXCLUDED` qualifier rules before handing them to the type coercer. Each is a
second copy of rules the binder owns.

Done when DML expressions bind through one row binder in `rizzdb-sql` (target table,
`EXCLUDED`, constant scopes; aggregate, subquery and parameter restrictions), the validators,
the `RETURNING` projection and the fast paths use its result instead of reading `ColRef`
names, and the DML corpus passes unchanged.

## Outcome

- New `crates/rizzdb-sql/src/row_bind.rs`: `RowScope` (constant, table, table being created,
  `ON CONFLICT`), `RowClause` (error place, parameters allowed), `RowBinder` (scope built once
  per statement), `BoundRowExpr` (bound, coerced expression plus the columns it reads) and
  `bind_returning` (output columns and items in one pass).
- Deleted from `dml.rs`: `validate_expr_restrictions`, `validate_live_row_expr`,
  `validate_conflict_row_expr`, `expr_references_col`, `single_pk_eq_literal`,
  `first_filter_column`, and the name lookups of `project_returning_rows`; deleted the qualifier
  rules and `collect_expr_cols` behind `row_expr.rs`, which now only evaluates. `DESCRIBE` of
  `RETURNING` uses `bind_returning`.
- Behavior: qualified names work wherever the binder accepts them (`WHERE t.id = 1` now takes
  the key fast path; `CHECK (t.v > 0)` in `CREATE TABLE`); `DESCRIBE` reports `RETURNING`
  errors as execution does. Error wording is kept; the DML corpus passes unchanged and the new
  test `dml_clauses_name_columns_as_the_binder_does` covers the qualified and error cases.
- Perf (callgrind instructions per statement vs `c425a706`, fresh database per run): point
  `UPDATE` +1.3%, qualified point `UPDATE` −24.6%, `UPDATE … RETURNING` −6.6%,
  `INSERT … RETURNING` + `DELETE` +1.8%, upsert +2.2%, 39-row range `UPDATE` 0.0%. Getting there
  needed `SqlBinder::bind_expr_lent` (the binder copied the scope on every expression) and one
  row scope per statement.
- ADR-0062 amended.

