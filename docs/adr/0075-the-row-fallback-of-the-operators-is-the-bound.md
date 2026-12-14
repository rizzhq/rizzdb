---
id: ADR-0075
title: "The row fallback of the operators is the bound executor"
status: accepted
created: 2026-12-14
issues: [ISS-73m5]
---

# ADR-0075 — The row fallback of the operators is the bound executor

## Context

When the vectorized operators could not compile a single-table statement (a function or type
they lack), a second expression evaluator ran it. It interpreted the `SqlExpr` AST row by
row with its own column resolution and comparison typing. It read its input through an AST
"base statement" built by heuristics: which `WHERE` conjuncts were plain, which columns to keep,
whether `ORDER BY`/`LIMIT` could move into the base. The aggregate fold, the FTS top-k
tie-break keys and the JSON pushdown's index probe used the same AST heuristics or the same
evaluator. So one statement could be typed one way by the binder and evaluated another way by
the fallback.

## Decision

- The operators' row fallback is the bound executor of correlated statements (ADR-0074), run
  over the reader directly (`exec_bound`):
  - the statement is bound once;
  - its input is the plain plan lowered from the bound `WHERE` (outer values do not apply);
  - the rest evaluates as `TypedExpr`.
- The scan of a bound single-table statement is one helper (`BoundTableScan`):
  - the conjuncts `lower_table_predicate` accepts filter the plan;
  - the plan reads only the slots the statement reads;
  - the remaining conjuncts compile over the scanned columns.

  The aggregate fold takes its keys, arguments and post-filter from it, and the JSON pushdown
  probes the index plan of the same lowered filter.
- FTS tie-break keys are bound over the tie columns and evaluated as `TypedExpr`.
- The `SqlExpr` evaluator (`eval_sql_expr`, `eval_sql_expr_with`, the scalar function
  dispatcher over `SqlExpr` arguments), the `SqlExpr` vector compiler (`compile_expr`), and the
  AST base-statement heuristics (`build_pruned_base`, `split_pushable_filter`,
  `try_push_order_limit`) are deleted.
- The bound executor reads relations through a small `Relations` trait: the virtual reader for
  correlated statements, or the reader itself for the fallback. Its plain statements run on the
  plain plan, never through a pushdown, so readers are never wrapped twice.

## Alternatives considered

- **Keep a separate row loop over `TypedExpr` in `expr_eval/scan.rs`:** that would be a third
  row executor beside the vector operators and the bound executor, with its own `ORDER BY` /
  `DISTINCT` / budget handling.
- **Make every function compile on the vector operators and drop the fallback:** this is the end
  state, but the operators still lack some functions and types. The fallback keeps those
  statements correct meanwhile, from the same bound statement.

## Consequences

- One expression evaluator over rows (`eval_typed_expr`) and one compiler for batches
  (`compile_typed_expr`), both over the binder's output.
- Aggregates over expressions scan only the columns they read (`agg_expr_key` −54%
  instructions).
- A statement the fallback runs uses the bound executor's operators (hash grouping, sort), not
  the vectorized ones; it is correct but not columnar.
