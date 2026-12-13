---
id: ISS-qp38
title: "Fix SQL silent wrong results and panics in LIMIT/OFFSET, correlated subqueries, UNION/DISTINCT/GROUP BY, STRING_AGG, and ARRAY"
status: planned
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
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
