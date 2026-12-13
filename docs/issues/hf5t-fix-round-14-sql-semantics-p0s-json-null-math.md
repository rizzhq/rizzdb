---
id: ISS-hf5t
title: "Fix Round 14 SQL semantics P0s: JSON null math panic, UNION type matching & DATE/TIMESTAMP common type, IN subquery Decimal/Float64 parity, strict branch type inference"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-hf5t — Fix Round 14 SQL semantics P0s: JSON null math panic, UNION type matching & DATE/TIMESTAMP common type, IN subquery Decimal/Float64 parity, strict branch type inference

## Goal

Fix all 4 confirmed P0 findings (plus 1 P1) from Red-Team Round 14 Domain 3 (SQL Parser, Binder, Planner & Execution Semantics):

1. **Release-build `unreachable!` panic in `eval_math_f64` on JSON `null` (`crates/rizzdb-query/src/sql/expr_eval.rs`):**
   - Handle `Ok(Value::Null) => Ok(None)` (and replace `unreachable!` with an explicit error) after `eval_cast(v, DataType::Float64)?`, so `SQRT`/`EXP`/`LN`/`POWER`/`POW` on `'null'::json` or `doc -> 'x'` when JSON is `null` return SQL `NULL` instead of panicking.
2. **`UNION` type matching & `Date`/`Timestamp` common type (`crates/rizzdb-core/src/types.rs`, `crates/rizzdb-query/src/sql/subquery.rs`):**
   - Add `(DataType::Date, DataType::Timestamp)` -> `Some(DataType::Timestamp)` to `DataType::common_type`, `Date -> Timestamp` coercion to `Value::coerce_to_type` & `try_coerce_cmp_literal`, and injective midnight-micros unification to `Value::sql_order_cmp`, `sql_set_eq`, and `sql_set_hash`.
   - Reject incompatible `UNION` column types in `exec_union_in_virtual` with `Error::InvalidQuery` instead of silently falling back to `DataType::Text`, while allowing untyped `NULL` literals to adopt the concrete type of other branches.
3. **`IN (SELECT ...)` vs `=` parity on `Decimal`/`Float64` + `Date`/`Timestamp` (`crates/rizzdb-sql/src/parser.rs`, `crates/rizzdb-query/src/sql/expr_eval.rs`):**
   - Match `sql_cmp_mixed` (and PostgreSQL) in `InValueSet::eval` for `(Decimal, Float64)` (probe `d.to_f64()`) and `(Float64, Decimal)` (lazily initialized `OnceLock<HashSet<F64>>` for O(1) lookup), while keeping `sql_set_eq`/`sql_order_cmp` exact 384-bit for transitive `DISTINCT`/`GROUP BY`/`ORDER BY`.
   - Permit `(Date, Timestamp)` cross-kind comparisons in `InValueSet::eval` and `expr_has_non_coercible_mixed_cmp`.
4. **Strict 3-state static type inference in `unify_float_branch_exprs` (`crates/rizzdb-query/src/sql/expr_eval.rs`):**
   - Replace `Option<DataType>` (which conflated SQL `NULL` with unknown expression type) with `InferredDt { Known(DataType), Null, Unknown }` so `CASE`/`COALESCE`/`GREATEST`/`LEAST` with an unknown-type or string-returning branch (`UPPER(...)`, `ScalarSubquery`, `Param`) never silently wraps the expression in `CAST(... AS DOUBLE PRECISION)`.

## Outcome

Fixed all 4 Round 14 Domain 3 P0s and 1 P1 structurally while respecting the `ADR-0026` single type-dispatch point:

- **JSON `null` math panic (`crates/rizzdb-query/src/sql/expr_eval.rs`):** `eval_math_f64` now returns `Ok(None)` when `eval_cast(..., Float64)` yields `Value::Null` (as for `'null'::json` / `doc -> 'x'`) and replaces `unreachable!` with an explicit `InvalidQuery` error.
- **`UNION` strict type matching & `Date`/`Timestamp` promotion (`crates/rizzdb-core/src/types.rs`, `crates/rizzdb-query/src/sql/subquery.rs`):** Added `Date::to_timestamp_micros`, `(Date, Timestamp) -> Timestamp` in `DataType::common_type`, `Value::coerce_to_type`, `Value::try_coerce_cmp_literal`, and injective midnight unification in `Value::sql_order_cmp`, `sql_set_eq`, and `sql_set_hash`. Updated `exec_union_in_virtual` to track untyped `NULL` literal columns per branch and reject incompatible `UNION` types with `Error::InvalidQuery` instead of silently coercing to `DataType::Text`.
- **`IN (SELECT ...)` vs `=` parity & `Date`/`Timestamp` predicates (`crates/rizzdb-core/src/types.rs`, `crates/rizzdb-sql/src/parser.rs`, `crates/rizzdb-query/src/sql/expr_eval.rs`):** Added `DataType::is_decimal`, `DataType::is_mixed_comparable`, and `Value::decimal_to_f64` at the `ADR-0026` dispatch point. Updated `InValueSet::eval` with O(1) `Decimal`/`Float64` matching (`d.to_f64()` + lazy `OnceLock<HashSet<F64>>`) matching `sql_cmp_mixed` and PostgreSQL (while keeping `sql_set_eq`/`sql_order_cmp` exact 384-bit for transitive `DISTINCT`/`GROUP BY`/`ORDER BY`), and routed `(Date, Timestamp)` comparisons in `InValueSet::eval` and `expr_has_non_coercible_mixed_cmp`.
- **Strict 3-state branch inference (`crates/rizzdb-query/src/sql/expr_eval.rs`):** Replaced `Option<DataType>` in `infer_scan_expr_dt` / `unify_float_branches_in_expr` with `InferredDt { Known(DataType), Null, Unknown }`, ensuring unknown-type or string-returning branches (`UPPER`, scalar subqueries, `$1` parameters) never trigger implicit `Float64` wrapping.
- **Verification:** Added permanent regression test `json_null_math_union_types_in_subquery_decimal_float_date_ts_and_branch_inference` in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs` across `RowStorage::Lsm` and `RowStorage::Column`; `scripts/check-closeout.py --pre-push` (1569/1569 passed) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` passed cleanly.
- **Friction / suggestions:** none.


