---
id: ISS-xyhn
title: "DML expressions, RETURNING and DML fast paths resolve names through the binder"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-zkp7]
split-from: ISS-hdw2
created: 2026-12-14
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
