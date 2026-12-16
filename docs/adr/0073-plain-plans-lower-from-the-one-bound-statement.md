---
id: ADR-0073
title: "Plain plans lower from the one bound statement"
status: accepted
created: 2026-12-14
issues: [ISS-h7w8, ISS-kff7, ISS-zsh6]
---

# ADR-0073 — Plain plans lower from the one bound statement

## Context

A single-table `SELECT` was bound by two binders with two typing rule sets. `SqlBinder` with
`TypeCoercer` (ADR-0062) bound it for describing, the typed checks, the aggregate plan
(ADR-0069) and the expression operators. A separate logical binder bound the plain part again,
straight from the AST into a `LogicalPlan`, with its own scoping, ORDER BY resolution and
literal coercion. The vectorized scan bound the statement a third time: its synthesized base
statement went through the logical binder, each item was bound separately, and the ORDER BY
keys were bound by binding the whole statement once more. Each copy was a place where a scoping
or typing rule could diverge. The logical binder, for example, rejected an `ORDER BY` name shared
by two different outputs, while `SqlBinder` silently took the first.

## Decision

- `SqlBinder` + `TypeCoercer` is the only binder. `rizzdb_sql::lower` turns its output into
  plans; nothing builds a `LogicalPlan` from the AST.
  - `lower_select` lowers a bound single-table statement: filter, plain or aggregate shape,
    sort, limit. `plan_select` is bind, coerce, lower.
  - `lower_table_predicate` lowers one filter conjunct over a base table's input slots.
  - `lower_aggregate_input` lowers the input of an `AggregatePlan`: scan, filter, aggregation
    to the aggregate row.
- Lowering keeps the plain operators' typing: operands of one type kind, Json compared only by
  `=`/`<>`, `LIKE` over Text, and casts of literals only. A bound expression the operators cannot
  evaluate does not lower. The statement then runs on the expression operators, and a direct
  plain call fails with the plain planner's error.
- Executors take the plan from the statement they already bound:
  - the native aggregate path runs `lower_aggregate_input` on its own bound statement;
  - the vectorized scan binds once. Lowerable `WHERE` conjuncts, the scanned columns, and the
    sort and limit (when every key is a column and nothing filters after the scan) become its
    `LogicalPlan`. The remaining conjuncts, the items and the other sort keys compile over the
    scanned columns from the same bound slots.
- `BoundSelect` keeps the parsed statement (`original`) only for nested statements, the ones
  the expression evaluator still runs. A `wildcard` flag records `*` in the select list.

## Alternatives considered

- **Keep the logical binder for the plain path only:** this is the duplicate MS-0032 removes.
  The two binders had already diverged, so keeping it means keeping a known source of P0s.
- **Lower `TypedExpr` into an extended `BoundExpr` (arithmetic, functions):** that would make
  `BoundExpr` a second expression IR. The expression operators already compile `TypedExpr`
  directly.

## Consequences

- A scoping or typing rule is written once, in `SqlBinder`. Plain, aggregate and vectorized
  plans all see the same resolution.
- Plain statements pay for `SqlBinder` instead of the smaller logical binder. Moving the scope
  instead of copying it, moving owned column lists, in-place coercion and dropping the top-level
  `original` copy bring short statements back to their earlier instruction counts. Aggregates
  and expression scans, which used to bind two or three times, are cheaper.
- The row interpreter's fallback (`expr_eval/scan.rs`) still builds an AST base statement.
  Deleting it is part of retiring the `SqlExpr` evaluator.

## Amendments

### 2026-12-14, ISS-kff7

The route of a single-table `SELECT` is chosen from its one bound statement, never from the
AST:

- The statement is bound once. When `lower_select` lowers it, it runs on the plain plan;
  otherwise it runs on the expression operators (vectorized scan, aggregate plan, row
  executor) with the same `BoundSelect`. `BoundSelect::is_aggregate` picks between the scan and
  the aggregate operators. There is no second attempt on another path after a runtime error:
  an `Int64` `SUM` overflow is an error on every path (ADR-0058).
- DML target selection uses the same rule: a lowerable `WHERE` runs on the plain plan.
- Statement rules that used to be checked by the executors are binder rules, checked once in
  strict binding: `ORDER BY` over a Json value, `SELECT DISTINCT` with an `ORDER BY` expression
  outside the select list, `SELECT *` without `FROM`, and aggregates or `GROUP BY` without
  `FROM`.
- The AST walkers that guessed the route (`select_needs_expr_eval`, the mixed-type comparison
  check and its type inference) and the executors' own name resolution (`build_scan_schema`,
  `resolve_col_in_meta`, `expand_group_by_aliases`, `collect_select_aggs`) are deleted. JSON
  pushdown takes the columns an aggregate reads from the select items, `GROUP BY` and `HAVING`
  directly.

### 2026-12-16, ISS-zsh6

The lowering to `LogicalPlan` and the logical planner itself (`lower`, `logical`, and the
`key_lookup` analysis of the syntax tree) are deleted. The old engine that ran them is gone, and
the new engine (`rizzdb-exec`) plans from the bound statement (`BoundSelect`) directly, so the IR
this ADR introduced has no reader left. `JoinKind` moved to the binder's IR (`ir.rs`).
