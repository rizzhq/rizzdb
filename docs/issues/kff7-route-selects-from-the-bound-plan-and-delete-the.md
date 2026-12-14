---
id: ISS-kff7
title: "Route SELECTs from the bound plan and delete the AST routing and type helpers in expr_eval"
status: done
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
adrs: [ADR-0073]
closed: 2026-12-14
---

# ISS-kff7 — Route SELECTs from the bound plan and delete the AST routing and type helpers in expr_eval

## Goal

MS-0032 exit criterion 2 is not met in the expression path. `expr_eval/scan.rs` (736 lines) and
`expr_eval/agg.rs` (399 lines) still decide how a statement runs by walking the raw
`SelectStmt`/`SqlExpr`, and they type and resolve names themselves:

- routing: `select_needs_expr_eval` and `select_has_non_coercible_mixed_cmp`, used in
  `sql/mod.rs`, `pk_fast.rs` and `dml.rs`;
- type inference: `infer_plain_operand_dt`;
- name resolution: `build_scan_schema`, `resolve_col_in_meta`, `expand_group_by_aliases`,
  `group_expr_matches`, `collect_select_aggs`.

The binder already decides all of this.

Done when the route (plain plan, typed operators, aggregate fold, row executor) is chosen from
the bound statement, these helpers are deleted, and `expr_eval/scan.rs` and `expr_eval/agg.rs`
hold no name or type resolution. No functional regression, and a perf A/B against the
previous commit, as for the other structural issues.

## Outcome

- **Routing from the bound statement:** a single-table `SELECT` is bound once
  (`bind_select` in `sql/mod.rs`). When `lower_select` lowers it, it runs on the plain plan;
  otherwise the same `BoundSelect` goes to the expression operators, and
  `BoundSelect::is_aggregate` picks the scan or the aggregate operators. Streaming and DML
  target selection use the same rule. The `SUM` overflow rerun on another path is gone.
- **Binder-owned statement rules:** `ORDER BY` over Json, `SELECT DISTINCT` with an `ORDER BY`
  expression outside the select list, `SELECT *` without `FROM`, and aggregates or `GROUP BY`
  without `FROM` are checked once in strict binding. Before, the executors checked them on
  the AST. `SELECT *` without `FROM` used to be stopped only by that AST check; with it gone,
  the binder expanded it to zero columns and the result batch panicked. The binder now rejects
  it, and the SLT corpus pins all four no-`FROM` cases.
- **Deleted helpers:** `select_needs_expr_eval`, `expr_needs_row_eval`,
  `select_has_non_coercible_mixed_cmp`, `expr_has_non_coercible_mixed_cmp`,
  `infer_plain_operand_dt`, `build_scan_schema`, `resolve_col_in_meta`,
  `resolve_col_in_schema`, `col_ref_matches`, `expand_group_by_aliases`, `group_expr_matches`,
  `collect_select_aggs`, `collect_aggs`, `AggSpec`, `validate_distinct_order_by`,
  `exec_agg_widening` and the executors' own aggregate detection (`select_is_aggregate`,
  `expr_contains_agg`), which now come from `rizzdb_sql::grouping`. JSON pushdown takes the
  columns an aggregate reads from the items, `GROUP BY` and `HAVING` directly. `pk_fast` keeps
  a local shape check (plain output columns) because it answers a key lookup without binding.
- **Size:** `expr_eval/scan.rs` 736 → 397 lines, `expr_eval/agg.rs` 399 → 271; the change
  is −1,032 / +287 lines in `rizzdb-query` and `rizzdb-sql`.
- **Verification:** `cargo nextest` for `rizzdb-query` and `rizzdb-sql` (250/250), pre-push
  (1,598 tests) and release differentials (356) pass. Callgrind A/B against the previous
  commit, instructions per query (17 queries, rerun on the final build for the short ones):
  `pk_lt_50` −2.6 %, `sql_pk_point` −1.3 %, `lit_scalar` +1.3 %, `agg_small` +3.8 % (≈5k
  instructions: the statement is lowered before the aggregate operators take it), all others
  within ±1.1 %.
- **ADR:** ADR-0073 amended (routing and binder-owned rules).
- **Left:** `json_pushdown.rs` and `fts_pushdown.rs` still analyse the AST for their pushdown
  shapes; `row_expr.rs` (DML) still uses `collect_expr_cols`. ISS-hdw2 decides what its lint
  allows.

