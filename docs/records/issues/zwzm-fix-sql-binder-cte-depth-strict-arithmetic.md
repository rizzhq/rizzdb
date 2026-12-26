---
id: IS-zwzm
title: "Fix SQL binder CTE depth, strict arithmetic/comparison/describe checks, and subquery probe/HAVING/short-circuit/IN-split invariants"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-zwzm — Fix SQL binder CTE depth, strict arithmetic/comparison/describe checks, and subquery probe/HAVING/short-circuit/IN-split invariants

## Goal

Eliminate all remaining P0/P1/P2 binder and subquery execution defects in `sql` and `exec-subq`:

1. **`rizzdb-sql` binder, scope, and `describe`/`bind` parity:**
   - Fix `collect_select_slots` and `remap_select_slots` (`row_bind.rs`) to pass `target_depth + 1`
     into `cte.query` and `cte.recursive_term`, matching `bind_select_ctes`'s scope stack depth so
     correlated CTEs inside DML subqueries remap outer slots without OOB panics.
   - Add outlined `#[inline(never)] finish_neg` and `finish_binop` (`ir/helpers.rs`, wired in
     `ir/bind_expr.rs`) validating strict numeric operand types at bind time (`-true`, `-'abc'`,
     `1 + 'a'`, `WHERE 1 + 'a'`, `NULL + 'a'`) without inflating `bind_expr_inner`'s debug stack
     frame.
   - Enforce bind-time ordered-comparison rejection on `Json` (`<`, `<=`, `>`, `>=`, `BETWEEN`,
     `ANY`/`ALL`) and `check_comparable_pair` on `NULLIF`, `PG_CMP_ANY_LIST`/`ALL_LIST`, and
     `PG_CMP_ANY_ARRAY`/`ALL_ARRAY`.
   - Switch `BindScope::push_join` (`ir/scope.rs`) to the single-authority
     `BinaryTypeCoercer::comparison_type`, rejecting `NATURAL [FULL] JOIN` across incompatible
     array types (`INT[]` vs `TEXT[]`).
   - Align `describe.rs` and `bound.rs`: qualify `table_scope` by `def.name` (stripping schema
     prefixes like `public.t`), hint bare `WHERE $n` as `Bool` in `UPDATE`/`DELETE`, and call
     `hint_select_ast_params` in `bound.rs` before strict binding `INSERT ... SELECT`.
2. **`rizzdb-exec` subquery probe, `HAVING` deferral, short-circuit, and `IN` splitting:**
   - Fix `probe_is_empty` (`subquery/mod.rs`) to substitute already-evaluated `values[0..k]` /
     `sets[0..k]` before stripping remaining subqueries from `JOIN ON` and `WHERE`, and plan
     directly via `select::plan` after verifying `plain(&probe)` — eliminating infinite mutual
     recursion on `JOIN ON (SELECT 1/0)` and preserving filtered emptiness on
     `WHERE id IN (SELECT id FROM empty_u)`.
   - Fix `split_aggregate` and `rebind_group_expr` (`subquery/split.rs`) to defer compound
     post-`HAVING` `SELECT`/`ORDER BY` expressions (`1 / g`, `nextval(...)`, `(SELECT 1/0)`) onto
     the outer `SELECT` above `s2.filter`, carrying only atomic group keys and aggregates in
     `agg.projections`.
   - Preserve left-to-right `AND` short-circuiting in `split_correlated` (`WHERE` and `INNER JOIN
     ON`) and `split_aggregate` (`HAVING`) by splitting only leading non-apply conjuncts and
     pulling the remaining `AND` chain as one expression.
   - Pull uncorrelated LHS subqueries via `self.with_pull_all().pull(expr, ...)` inside
     `PullMode::pull`'s `InSubquery` branch so `(SELECT 1) IN (SELECT ... WHERE u.id = t.id)`
     plans cleanly.

## References

- `refs/postgres/src/backend/parser/parse_oper.c` (strict bind-time operator resolution for unary
  `-`, arithmetic, and comparison operators before execution).
- `refs/postgres/src/backend/optimizer/plan/subselect.c` (post-`HAVING` targetlist evaluation and
  left-to-right short-circuit guard preservation across correlated subplans).

## Outcome

- Fixed CTE scope depth (`target_depth + 1`) in `row_bind.rs` (`collect_select_slots` and
  `remap_select_slots`), preventing OOB panics on correlated CTEs inside DML subqueries.
- Added outlined `#[inline(never)] finish_neg` and `finish_binop` (`ir/helpers.rs`, wired in
  `ir/bind_expr.rs`) enforcing strict bind-time numeric operand checks without regressing deep-chain
  debug stack usage; added bind-time ordered-`Json` rejection and `check_comparable_pair` coverage
  for `NULLIF` and `PG_CMP_ANY/ALL_{LIST,ARRAY}`.
- Switched `BindScope::push_join` (`ir/scope.rs`) to single-authority
  `BinaryTypeCoercer::comparison_type`; aligned `describe.rs` and `bound.rs` (`def.name` table
  qualifier, `UPDATE`/`DELETE` `WHERE $n` `Bool` hinting, pre-bind `hint_select_ast_params`).
- Rewrote `probe_is_empty` (`subquery/mod.rs`) to substitute already-evaluated subqueries, strip
  remaining `JOIN ON`/`WHERE` subqueries, and plan directly via `select::plan`, eliminating infinite
  recursion and preserving filtered-empty short-circuiting.
- Fixed `split_aggregate` / `rebind_group_expr` (`subquery/split.rs`) to defer compound post-`HAVING`
  expressions above `s2.filter`, preserved left-to-right `AND` short-circuiting across `WHERE`,
  `INNER JOIN ON`, and `HAVING`, and enabled `with_pull_all()` on `InSubquery` LHS in `PullMode`.
- Added permanent regression oracles (`sql_binder_r7_cte_depth_arith_json_natural_join_and_describe_parity_oracle`
  and `exec_subq_r7_probe_having_defer_short_circuit_and_in_lhs_oracle`); verified with
  `scripts/check-closeout.py --pre-push` and `scripts/records.py check`.
