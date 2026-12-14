---
id: ISS-73m5
title: "The SqlExpr evaluator is deleted: row fallbacks and FTS tie keys evaluate bound TypedExpr"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-4k7w]
created: 2026-12-14
---

# ISS-73m5 — The SqlExpr evaluator is deleted: row fallbacks and FTS tie keys evaluate bound TypedExpr

## Goal

The `SqlExpr` interpreter (`expr_eval::eval_sql_expr` / `eval_sql_expr_with`) is a second
expression evaluator beside `eval_typed_expr` and the compiled vector expressions, with its own
typing (`sql_cmp_mixed`, `infer_expr_static_dt`). ISS-h7w8 left these callers:
- the row loop of `expr_eval/scan.rs` (the fallback when the vectorized scan does not compile),
  which also still builds an AST base statement (`build_pruned_base`, `split_pushable_filter`,
  `try_push_order_limit`);
- the aggregate fallback `exec_agg_from_rows` / `exec_agg_widening`;
- the FTS top-k tie-break keys in `fts_pushdown.rs`;
- `correlated.rs`, which ISS-4k7w moves off it.

When this issue closes, each of these evaluates the bound, coerced `TypedExpr` of the one bound
statement (ADR-0073), the AST base statements and their heuristics are gone, and
`eval_sql_expr`, `eval_sql_expr_with` and `infer_expr_static_dt` are deleted.
