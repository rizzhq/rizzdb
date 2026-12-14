---
id: ISS-73m5
title: "The SqlExpr evaluator is deleted: row fallbacks and FTS tie keys evaluate bound TypedExpr"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-4k7w]
created: 2026-12-14
adrs: [ADR-0075]
closed: 2026-12-14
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

## Outcome

The `SqlExpr` evaluator is deleted; every row-level evaluation runs on the bound statement
(ADR-0075).

- **Row fallback:** when the vector scan or the aggregate fold does not compile a statement,
  `bound_exec::exec_bound` runs it. That is the same executor as correlated statements
  (ADR-0074), here over the reader directly through a `Relations` trait, so readers are
  never wrapped twice.
- **Aggregate fold:** `vec_agg::exec_aggregate` reads through `vec_expr::BoundTableScan`.
  The `WHERE` conjuncts the plain plan accepts filter the plan, only the read slots are
  scanned, and keys, arguments and the post-filter compile over the scanned columns.
- **FTS top-k tie keys:** bound over the tie columns and evaluated as `TypedExpr`.
- **JSON pushdown index probe:** plans the bound statement's lowered filter
  (`pushed_filter_scan`).
- **Deleted:**
  - `eval_sql_expr` and `eval_sql_expr_with`;
  - the `SqlExpr` scalar-function dispatcher (`eval_scalar_func`);
  - the `SqlExpr` vector compiler (`compile_expr`);
  - the row loop of `expr_eval/scan.rs` and `exec_agg_from_rows`;
  - `build_pruned_base`, `split_pushable_filter(_with_schema)`, `try_push_order_limit`,
    `infer_empty_meta`, `eval_row_order_keys` and their helpers.
  - `infer_expr_static_dt` went with ISS-4k7w.
- **Found:** `GROUP BY <ordinal>` over an expression item fails, a defect present since
  `046e439`; filed as ISS-rnen.
- **Tests:** 1,590/1,590.
- **Results:** identical to the ISS-4k7w build on the 25 bench-plan and 4 correlated
  queries, and on the 11 FTS/JSON queries that run. The twelfth (`j_group`, `GROUP BY 1`)
  fails the same way in both builds (ISS-rnen).
- **Performance, callgrind (median of 3) vs the ISS-4k7w build:**

  | Query | Δ instructions |
  |---|---:|
  | `agg_expr_key` | −54.1% |
  | `max_cat2` | −0.6% |
  | `corr_scalar_pk` | +0.3% |
  | `lit_scalar` | +0.5% |
  | `scalar_subq` | +0.7% |
  | `corr_scalar_agg` | +0.8% |

- **Production LOC:** `rizzdb-query` 40,027 + `rizzdb-sql` 9,076 = 49,103 (milestone baseline
  54,169).

