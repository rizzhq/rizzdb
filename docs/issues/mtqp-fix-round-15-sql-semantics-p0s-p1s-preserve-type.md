---
id: ISS-mtqp
title: "Fix Round 15 SQL semantics P0s & P1s: preserve ::type[] casts on ARRAY literals & ANY/ALL, fix NULLIF type inference, and fix correlated GROUP BY / column alias / HAVING SUM widening / JOIN ON scoping"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-mtqp — Fix Round 15 SQL semantics P0s & P1s: preserve ::type[] casts on ARRAY literals & ANY/ALL, fix NULLIF type inference, and fix correlated GROUP BY / column alias / HAVING SUM widening / JOIN ON scoping

## Goal

Fix both confirmed P0 findings and all 4 P1 findings from Red-Team Round 15 Domain 3 (SQL & Semantics):

1. **P0-1 — Preserve `::type[]` and `CAST(... AS type[])` element casts (`crates/rizzdb-sql/src/parser.rs`, `crates/rizzdb-query/src/sql/expr_eval.rs`):**
   - In `parse_quantified_cmp`: capture `(elem_dt, elem_bound)` (and bare `NUMERIC[]`) when `::type[]` follows `ARRAY[...]` and wrap each element in `SqlExpr::Cast` (or `PG_CAST_NUMERIC`) instead of discarding the cast.
   - In `parse_postfix_tail` (`::type[]`) and `parse_cast` (`CAST(expr AS type[])`): unify via `apply_array_cast`, wrapping elements of `PG_ARRAY(...)` in typed casts and emitting `PG_CAST_ARRAY` / `PG_CAST_ARRAY_NUMERIC` for non-literal array expressions (e.g. `'{1.4,2.6}'::int[]`, `col::int[]`, `ARRAY(SELECT ...)::int[]`) instead of silently replacing `type[]` with `DataType::Text`.
2. **P0-2 — Fix `NULLIF(a, b)` type inference (`crates/rizzdb-query/src/sql/expr_eval.rs`):**
   - `NULLIF(a, b)` always returns the type of its first argument `a`, never `common_type(a, b)`. Move `"NULLIF"` out of `fold_inferred_common_dt` in `infer_scan_expr_dt` so `COALESCE(NULLIF(9007199254740993, 2.0::float8), 0)` preserves exact `Int64` instead of losing precision via `CAST(... AS Float64)`.
3. **P1-1 — Correlated subqueries in `SELECT`/`HAVING` with `GROUP BY` (`crates/rizzdb-query/src/sql/subquery.rs`):**
   - When `try_exec_correlated` rewrites correlated subqueries in `SELECT`/`HAVING` into synthetic `__corr_N` columns on a query with `!select.group_by.is_empty()`, append those synthetic `__corr_N` column refs to `new_group_by` so the grouped outer query accepts them.
4. **P1-2 — `GROUP BY` alias matching `SelectItem::Column` (`crates/rizzdb-query/src/sql/expr_eval.rs`):**
   - Include `SelectItem::Column { alias: Some(a), .. }` alongside `SelectItem::Expr { alias: Some(a), .. }` in `all_plain_group_by` so `SELECT a AS x, SUM(b) + 1 FROM t GROUP BY x` resolves `x` cleanly.
5. **P1-3 — `SUM` overflow widening in `HAVING`/`ORDER BY` (`crates/rizzdb-query/src/sql/mod.rs`):**
   - Extend the `Error::NumericOverflow` `SUM` widening fallback in `exec_select_plain` to detect `SUM`/`SUM(DISTINCT ...)` in `select.having` and `select.order_by` in addition to `select.items`.
6. **P1-4 — Qualify lifted `INNER JOIN ... ON` columns left-to-right (`crates/rizzdb-query/src/sql/expr_eval.rs`):**
   - Before `split_complex_inner_join_on` lifts complex `ON` conjuncts into `post_filter`, qualify unqualified `SqlExpr::Column` references against the left-to-right join scope visible at that `ON` clause so later joins with same-named columns do not trigger spurious ambiguity errors.

## Outcome

- Unified typed array casting (`::type[]` and `CAST(... AS type[])`) across `parse_quantified_cmp`, `parse_postfix_tail`, and `parse_cast_expr` in `crates/rizzdb-sql/src/parser.rs` via `cast_array_element` and `apply_array_cast`, and added `PG_CAST_ARRAY` / `PG_CAST_ARRAY_NUMERIC` evaluation in `crates/rizzdb-query/src/sql/expr_eval.rs` so element coercion and validation work uniformly across `ARRAY[...]::type[]`, `ANY/ALL(ARRAY[...]::type[])`, `CAST(... AS type[])`, and `'{...}'::type[]`.
- Fixed `NULLIF(a, b)` type inference in `infer_scan_expr_dt` (`crates/rizzdb-query/src/sql/expr_eval.rs`) to inherit only the first argument's type instead of `fold_inferred_common_dt(a, b)`, preserving exact `Int64` precision inside `COALESCE(NULLIF(int64, float8), 0)`.
- Fixed all 4 Domain 3 P1s plus a related mixed-numeric `HAVING` planner gap:
  - Appended non-aggregate synthetic `__corr_N` column refs from `SELECT`/`HAVING`/`ORDER BY` into `new_group_by` in `try_exec_correlated` (`crates/rizzdb-query/src/sql/subquery.rs`).
  - Included `SelectItem::Column { alias: Some(a), .. }` in `all_plain_group_by` (`crates/rizzdb-query/src/sql/expr_eval.rs`).
  - Extended `SUM`/`SUM(DISTINCT ...)` overflow widening detection (`select_has_sum_agg` in `crates/rizzdb-query/src/sql/mod.rs`) to cover `HAVING` and `ORDER BY`, and extended `expr_has_non_coercible_mixed_cmp` (`expr_eval.rs`) to infer `SqlExpr::Agg` operand types so mixed-numeric `HAVING` comparisons (e.g. `HAVING SUM(v) > 10000000000000000000`) route cleanly to `expr_eval`.
  - Qualified unqualified `SqlExpr::Column` references against left-to-right join scope in `split_complex_inner_join_on` (`crates/rizzdb-query/src/sql/expr_eval.rs`) before lifting complex `ON` conjuncts into `post_filter`.
- Added permanent Lsm+Column regression test `sql_array_element_casts_nullif_typing_and_group_join_scoping` in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`.
- Verified via `scripts/check-closeout.py --pre-push` (1576/1576 tests, clippy, fmt, xtask, records) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
- Friction / suggestions: none.


