---
id: ISS-9yaj
title: "Fix Round 13 SQL semantics P0s: exact transitive Decimal/Float64 equality & CASE group key unification, reject correlated outer-only aggregates"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-9yaj — Fix Round 13 SQL semantics P0s: exact transitive Decimal/Float64 equality & CASE group key unification, reject correlated outer-only aggregates

## Goal

Fix both P0 SQL semantics defects discovered in Red-Team Round 13 (Domain 3):

1. **Exact transitive `Decimal`/`Float64` set equality & ordering + `CASE`/`COALESCE` float-branch unification (`crates/rizzdb-core/src/types.rs`, `crates/rizzdb-query/src/sql/`):**
   - Implement exact zero-allocation stack-only 384-bit `cmp_decimal_f64` and double-rounding-free `Decimal::to_f64` in `crates/rizzdb-core/src/types.rs`, wiring `cmp_decimal_f64` into both `Value::sql_set_eq` and `Value::sql_order_cmp` so `(Int64, Decimal, Float64)` equality and ordering are strictly transitive and consistent with `Value::sql_set_hash` (eliminating row-order-dependent `COUNT/SUM/AVG(DISTINCT)` and non-transitive `HashMap`/`sort_by` behavior).
   - Unify mixed numeric `CASE` / `COALESCE` / `GREATEST` / `LEAST` expressions whose inferred SQL common type is `Float64` before execution (`exec_select_core`), so `GROUP BY` / `DISTINCT` / `COUNT(DISTINCT)` evaluate all branches to `Float64` up front rather than emitting duplicate identical `Float64` group keys after `reconcile_result_columns`.
2. **Reject correlated subqueries aggregating outer-only columns (`crates/rizzdb-query/src/sql/subquery.rs`):**
   - Validate correlated subqueries (in `try_exec_correlated_select` and inside `subst_outer_in_select`) and return `Err(Error::Unsupported { .. })` whenever an aggregate (`SelectItem::Agg`, `OrderTarget::Agg`, `SqlExpr::Agg`, or `STRING_AGG`/`STRING_AGG_DISTINCT`) references at least one outer column and zero inner columns (e.g. `SELECT (SELECT SUM(a.v) FROM b ...) FROM a`), instead of silently substituting each outer row as an inner constant. Mixed inner+outer aggregates (e.g. `SUM(b.x + a.v)`) remain supported.

## Outcome

Both Round 13 Domain 3 SQL semantics P0 defects are fixed with permanent unit and end-to-end SQL regression tests:

- **Exact transitive `Decimal`/`Float64` set equality & ordering (`crates/rizzdb-core/src/types.rs`):**
  - Implemented zero-allocation stack-only 384-bit `cmp_decimal_f64` and double-rounding-free `Decimal::to_f64`, wired into both `Value::sql_set_eq` and `Value::sql_order_cmp` so `(Int64, Decimal, Float64)` equality and total-preorder ordering are mathematically transitive and consistent with `Value::sql_set_hash` (while preserving binary `WHERE double_col = 10.1` predicate behavior).
- **SQL `CASE`/`COALESCE`/`GREATEST`/`LEAST` float-branch unification (`crates/rizzdb-query/src/sql/{expr_eval,mod}.rs`):**
  - Added `expr_eval::unify_float_branch_exprs` in `exec_select_core` to cast mixed numeric `CASE`/`COALESCE`/`GREATEST`/`LEAST` expressions whose inferred SQL common type is `Float64` before `GROUP BY`, `SELECT DISTINCT`, and `COUNT/SUM/AVG(DISTINCT)` run, eliminating duplicate identical `Float64` group keys and row-order sensitivity near `2^53`.
- **Correlated outer-only aggregate rejection (`crates/rizzdb-query/src/sql/subquery.rs`):**
  - Added `validate_correlated_outer_aggs_in_select` / `validate_outer_expr_correlated_aggs` at the entry of `try_exec_correlated` (covering empty outer tables too) and before every `subst_outer_in_select` in `eval_corr_expr_lazy`, rejecting `SelectItem::Agg`, `OrderTarget::Agg`, `SqlExpr::Agg`, and `STRING_AGG`/`STRING_AGG_DISTINCT` over outer-only columns with `Error::Unsupported` while keeping mixed inner+outer and pure-inner aggregates working.
- **Verification:** `scripts/check-closeout.py --pre-push` (1565/1565 tests, including `decimal_f64_exact_set_eq_transitivity_and_hash_consistency` and `numeric_set_transitivity_case_group_key_unification_and_correlated_outer_agg_guard` across `Lsm` and `Column` storage) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` passed cleanly.


