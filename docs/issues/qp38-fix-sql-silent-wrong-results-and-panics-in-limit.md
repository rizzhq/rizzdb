---
id: ISS-qp38
title: "Fix SQL silent wrong results and panics in LIMIT/OFFSET, correlated subqueries, UNION/DISTINCT/GROUP BY, STRING_AGG, and ARRAY"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-qp38 — Fix SQL silent wrong results and panics in LIMIT/OFFSET, correlated subqueries, UNION/DISTINCT/GROUP BY, STRING_AGG, and ARRAY

## Goal

Fix all Round 1 independent Red-Team SQL correctness, silent-wrong-result, and panic findings
structurally:

1. **Canonical `LIMIT`/`OFFSET` expression lowering:** Lower `limit_expr`/`offset_expr` inside
   `exec_select` and recurse into all expression subqueries (`InSubquery`, `Exists`,
   `ScalarSubquery`) so embedded `query()` and DML/subquery clauses never silently drop limits.
2. **Safe type reconciliation in correlated subqueries & `UNION`:** Reconcile correlated scalar
   subquery output columns across all rows instead of latching row 0; widen
   `DataType::common_type(Int64, Decimal)` to accommodate 19 integer digits and propagate
   coercion errors in `exec_union_in_virtual`.
3. **Canonical numeric equivalence in `GROUP BY` / `DISTINCT` / `COUNT|SUM|AVG(DISTINCT)`:**
   Use SQL-set hashing/equality across mixed-scale `Decimal` and cross-numeric values in
   `ExprAggState`, `expr_eval.rs`, and `fts_pushdown.rs`.
4. **Real `STRING_AGG`, `ARRAY(SELECT ...)`, `ARRAY_UPPER`, and `WITH ORDINALITY`:** Replace
   scalar `STRING_AGG` no-op with a real aggregate, add `SqlExpr::ArraySubquery`, validate `dim`
   and empty arrays in `ARRAY_UPPER`, and honor `WITH ORDINALITY` + table-function column aliases.
5. **Correlated subquery, `LEFT JOIN`, and qualifier correctness:** Fix `ORDER BY` alias
   precedence, correlated `IN` + LHS rewrites, `WHERE`/`CASE` short-circuiting, cross-numeric
   `IN (SELECT ...)`, computed `LEFT JOIN ON`, and strict qualifier checks in fast paths.

## Outcome

Fixed all Round 1 SQL correctness, silent-wrong-result, and panic findings structurally:

- **Canonical `LIMIT`/`OFFSET` lowering (`crates/rizzdb-query/src/sql/{mod.rs, subquery.rs}`):**
  `lower_limit_offset` now runs unconditionally inside `exec_select` and `exec_in_virtual` and
  recurses through all expression subqueries (`InSubquery`, `Exists`, `ScalarSubquery`,
  `ArraySubquery`), ensuring embedded `execute_sql_query`, DML `WHERE` subqueries, and derived
  tables never silently drop expression limits/offsets.
- **Safe type reconciliation & numeric promotion (`crates/rizzdb-core/src/types.rs`,
  `crates/rizzdb-query/src/sql/subquery.rs`):** Widened `DataType::common_type(Int64, Decimal)`
  to hold all 19 `i64` integer digits plus scale; preserved non-NULL branch types over `NULL`-only
  `UNION` branches and propagated `coerce_to_type` errors via `?`; reconciled correlated subquery
  output columns across all rows via `reconcile_result_columns` instead of latching row 0.
- **Canonical SQL numeric equivalence (`crates/rizzdb-core/src/types.rs`,
  `crates/rizzdb-sql/src/parser.rs`, `crates/rizzdb-query/src/sql/{expr_eval.rs, fts_pushdown.rs}`):**
  Unified `Value::sql_set_eq` / `Value::sql_set_hash` across `Int64`, `Decimal`, and `Float64`
  (canonical numeric tag + normalized `f64` hash, exact mixed comparison for equality), wrapped
  `GROUP BY`, `DISTINCT`, and `COUNT`/`SUM`/`AVG(DISTINCT)` hash tables with `SqlSetValue`, and
  enabled $O(1)$ cross-numeric `InValueSet::eval` routed via `expr_has_non_coercible_mixed_cmp`.
- **Real `STRING_AGG`, `ARRAY(SELECT ...)`, `ARRAY_UPPER`, `WITH ORDINALITY`, and column aliases
  (`crates/rizzdb-sql/src/{parser.rs, binder.rs, describe.rs}`,
  `crates/rizzdb-query/src/sql/{expr_eval.rs, fts_pushdown.rs, subquery.rs}`):** Implemented
  `AggSpec::StringAgg` with `DISTINCT`, `GROUP BY`/`HAVING`/`ORDER BY`, NULL-delimiter handling,
  clause validation, and `QueryMemoryPool` + `MAX_SCALAR_STRING_BYTES` bounds; added
  `SqlExpr::ArraySubquery` formatted via `format_pg_array_values`; fixed `ARRAY_UPPER` dimension
  and empty-array handling; implemented `WITH ORDINALITY` and column alias lists on table
  functions and derived tables.
- **Correlated subqueries, complex `LEFT JOIN ON`, and strict qualifiers
  (`crates/rizzdb-query/src/sql/{mod.rs, expr_eval.rs, subquery.rs}`):** Added
  `eval_corr_expr_lazy` for `WHERE`-first filtering and lazy `CASE`/`AND`/`OR`/`COALESCE`
  short-circuiting, correlated `IN`/`ARRAY` support with LHS outer rewrites, `ORDER BY` explicit
  alias precedence, and complete `subst_outer_in_select` recursion (`Agg`, `ORDER BY`, CTEs,
  derived tables, `limit_expr`/`offset_expr`); added `exec_joins_with_expr_on` for outer/semi/anti
  joins with computed or cross-numeric `ON` predicates; tightened table-alias qualifier checks in
  `analyze_pk_select`, `eval_row_order_keys`, and `pass_through`.
- **Verification:** Added `sql_semantics_hardening_regression` in
  `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`. Passed `scripts/check-closeout.py --pre-push`
  (1,515/1,515 tests, `fmt`, `clippy --all-targets`, `xtask`, `records check`) and
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.

