---
id: ISS-kff7
title: "Route SELECTs from the bound plan and delete the AST routing and type helpers in expr_eval"
status: in-progress
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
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
