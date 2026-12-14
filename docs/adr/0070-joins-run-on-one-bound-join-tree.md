---
id: ADR-0070
title: "Joins run on one bound join tree"
status: accepted
created: 2026-12-14
issues: [ISS-d931]
---

# ADR-0070 — Joins run on one bound join tree

- **Related:** ADR-0068, ADR-0069

## Context

A join statement was executed by one of three paths, chosen by what each could express:
- `execute_logical` evaluated `LogicalPlan::Join` trees from the logical binder. That binder has
  its own `BoundExpr` language and scoping, and its own key lookups, `LIMIT` lookups and
  streamed probes.
- A nested-loop row join in the expression interpreter ran outer joins whose `ON` was not a
  column equality.
- The aggregate row loop ran on top of that.

Each path re-derived the scoping of the `FROM` clause, budgeting and cancellation. A rule fixed
in one stayed broken in the others.

## Decision

- Every `SELECT` whose `FROM` clause joins tables runs on the join tree (`sql/join_tree.rs`).
  The tree is built from the bound plan (`BoundSelect` joins and `BindScope` slots), and its
  expressions are bound, coerced `TypedExpr`s.
- Planning the tree:
  - A `WHERE` conjunct runs at the first step where all its slots exist. On one leaf that no
    `LEFT JOIN` null-supplies, it is pushed into that leaf's scan. At an inner step it joins
    that step's `ON`. Otherwise it filters after that step.
  - `ON` splits into equality keys of the same type, conjuncts on the joined table (pushed into
    its scan) and a residual.
  - Leaves are single-table physical plans. Pushed conjuncts the planner understands keep
    index, key-range and columnar access paths; the rest filter the leaf's batches.
  - Only slots that a key, residual, filter or output reads are carried.
  - The larger side of an inner join probes. A small side whose join key is the other side's
    key reads that side by key (an `IN` list for the planner).
  - `ORDER BY` on the first table's columns with `LIMIT`, when every join yields at most one
    row: the first table is read in order a window at a time and the joins are key reads.
- Execution:
  - Build sides are materialized and charged to the query pool.
  - The probe side streams batch by batch, polling cancellation.
  - Probe output is produced in bounded chunks.
- Aggregates fold the tree's stream through the bound `AggregatePlan` (ADR-0069). Plain
  statements evaluate items and order keys over it.
- `EXPLAIN` prints the tree: the joins left-deep, with each leaf's physical scan.
- The logical binder and `LogicalPlan` describe one table only. A join that does not plan as a
  tree is an error, not a fallback.

## Alternatives considered

- **A `TypedExpr` residual on `LogicalPlan::Join`:** every rewrite that moves or prunes
  columns in `rewrite.rs` would have to remap it, and the binder's second expression language
  would stay.
- **Keep `execute_logical` as a fallback:** a second executor keeps a second set of rules, the
  defect this replaces.

## Consequences

- A join kind (`RIGHT` / `FULL`), a join order or a new access path is added once, in the tree.
- The join operators are not yet operators of a general physical plan: a derived table or CTE
  is materialized before it joins.
- `pg_catalog` tables join through the same tree as user tables.
