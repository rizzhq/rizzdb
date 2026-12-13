---
id: ISS-h5e5
title: "Fix Round 17 SQL P0 and P1 findings across parser, LIMIT/OFFSET, branch coercion, and FTS aliases"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-h5e5 — Fix Round 17 SQL P0 and P1 findings across parser, LIMIT/OFFSET, branch coercion, and FTS aliases

## Goal

Fix all 3 confirmed P0 and 6 confirmed P1 defects reported by independent Red-Team Round 17
(Domain 3: SQL & Semantics):

1. **P0 — Unbounded chained `::type[]` casts in `parse_quantified_cmp` (`parser.rs`):**
   - `while self.consume_if(&Token::DoubleColon)` wrapped `ARRAY[...]` elements in `SqlExpr::Cast`
     without `enter_chain_step` or `check_height`, permitting ~130k-deep recursive `Box<SqlExpr>`
     chains that overflow the stack on drop. Enforce `enter_chain_step` and `check_height` per cast.
2. **P0 — `pass_through` and `flatten_derived_select` silently drop `limit_expr`/`offset_expr` (`subquery.rs`):**
   - Bail out (`return None`) in both passes whenever `select.limit_expr.is_some() || select.offset_expr.is_some()`.
3. **P0 — Incomplete branch common-type unification (`expr_eval.rs`):**
   - Extend `unify_float_branch_exprs` to unify mixed `Int64`+`Decimal` (`PG_CAST_NUMERIC`),
     `Float64`, and `Date`+`Timestamp` (`Cast`) branches in `CASE`/`COALESCE`/`GREATEST`/`LEAST`,
     and include `select.joins[i].on` in both candidate detection and rewriting.
4. **P1 — Non-subquery non-foldable `LIMIT`/`OFFSET` expressions silently ignored (`subquery.rs`):**
   - Route any `select.limit_expr.is_some() || select.offset_expr.is_some()` through virtual
     evaluation so `LIMIT col` / `OFFSET bogus_col` return `Error::InvalidQuery`.
5. **P1 — Ambiguous unqualified `GROUP BY` columns silently resolved in `vec_expr::build_direct_agg_projection` (`vec_expr.rs`):**
   - Require a unique match in `effective_group_by` and bail out (`None`) on ambiguity so
     `finish_agg_rows` raises the ambiguous-column error.
6. **P1 — Correlated subqueries inside `SUM`/`AVG` fail with `SUM(Text)` on empty outer rows or untaken `CASE` (`subquery.rs`):**
   - Infer `CorrelatedNode.default_dt` statically for `ScalarSubquery`, `Case`, and `COALESCE`
     from `vreader` and `outer_schema` instead of hardcoding `DataType::Text`.
7. **P1 — `EXP` and `POWER` reject valid PostgreSQL `NaN`/`Infinity` float inputs (`expr_eval.rs`):**
   - Only raise `NumericOverflow` when finite inputs produce non-finite outputs, and guard
     `exp.fract() != 0.0` with `exp.is_finite()`.
8. **P1 — `fts_pushdown::plan_fts_select` rejects valid `GROUP BY` / `HAVING` output aliases (`fts_pushdown.rs`):**
   - Expand `select.group_by` via `expand_group_by_aliases` before column collection and allow
     unqualified SELECT output aliases in `HAVING`.
9. **P1 — `parse_quantified_cmp` discards `lhs` on empty `ARRAY[]` literals (`parser.rs`):**
   - Emit `PG_CMP_ANY_ARRAY` / `PG_CMP_ALL_ARRAY` with `lhs` and `"{}"` so `lhs` is bound and
     evaluated (preserving unknown-column and runtime errors like `1/0`).

Add permanent regression tests covering all 9 fixes across both `Lsm` and `Column` storage.

## Outcome

- **Parser `ANY`/`ALL` array bounds & empty `ARRAY[]` (`crates/rizzdb-sql/src/parser.rs`):**
  - Enforced `enter_chain_step` and `check_height` on every `::type[]` cast iteration in `parse_quantified_cmp`, preventing unbounded recursive `Box<SqlExpr>` chains from overflowing the stack on drop.
  - Emitted `PG_CMP_ANY_ARRAY` / `PG_CMP_ALL_ARRAY` with `lhs` and `"{}"` for empty `ARRAY[]` literals instead of discarding `lhs`, preserving column binding and runtime errors (`1/0`) while matching PostgreSQL `NULL` semantics.
- **`LIMIT`/`OFFSET` expression preservation & validation (`crates/rizzdb-query/src/sql/subquery.rs`):**
  - Guarded `pass_through` and `flatten_derived_select` to bail out (`None`) whenever `select.limit_expr.is_some() || select.offset_expr.is_some()`.
  - Updated `select_has_subqueries` to route any deferred `limit_expr`/`offset_expr` through virtual evaluation so non-subquery column expressions (`LIMIT col`, `OFFSET bogus_col`) fail with `Error::InvalidQuery`.
- **Branch common-type unification & `EXP`/`POWER` float parity (`crates/rizzdb-query/src/sql/expr_eval.rs`):**
  - Extended `unify_float_branch_exprs` with `wrap_branch_common_dt` covering `Int64`+`Decimal` (`Cast` to `common_dt` when scale <= 19 to preserve target scale, with `PG_CAST_NUMERIC` fallback for extreme scales), `Float64`, and `Date`+`Timestamp` (`Cast`) across `CASE`/`COALESCE`/`GREATEST`/`LEAST`, and included `select.joins[i].on` in both candidate detection and rewriting.
  - Updated `POWER` and `EXP` to accept PostgreSQL `NaN`/`Infinity` float inputs and only raise `NumericOverflow` when finite inputs overflow (and guarded `exp.fract() != 0.0` with `exp.is_finite()`).
- **Direct agg ambiguity, correlated default types, and FTS aliases (`vec_expr.rs`, `subquery.rs`, `fts_pushdown.rs`):**
  - Required unique matches against `effective_group_by` in `vec_expr::build_direct_agg_projection` so ambiguous unqualified `SELECT`/`ORDER BY` columns fall back to `finish_agg_rows` error reporting.
  - Exposed `expr_eval::infer_expr_static_dt` and wired `infer_corr_default_dt` in `subquery.rs` so `CorrelatedNode.default_dt` infers static types for `ScalarSubquery`, `Case`, and `COALESCE` instead of defaulting to `DataType::Text`.
  - Expanded `select.group_by` via `expand_group_by_aliases` in `fts_pushdown::plan_fts_select` and allowed unqualified `SELECT` output aliases in `HAVING`.
- **Regression test (`crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`):**
  - Added `sql_array_cast_bounds_limit_subqueries_branch_coercion_and_fts_aliases` (`0.058 s`), covering all 9 fixes across both `Lsm` and `Column` storage.

