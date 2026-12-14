---
id: ADR-0069
title: "One bound aggregate plan for grouped SELECTs"
status: accepted
created: 2026-12-14
issues: [ISS-gkw3]
---

# ADR-0069 — One bound aggregate plan for grouped SELECTs

- **Related:** ADR-0062, ADR-0068

## Context

A grouped `SELECT` was run by three executors with their own grouping rules: a columnar path
that matched `SqlExpr` items against `GROUP BY` text, a row interpreter for `STRING_AGG` and
`SUM` widening, and a plain-aggregate shortcut. Each re-derived the same rules in `rizzdb-query`:
- output aliases in `GROUP BY` and `HAVING`;
- which columns a grouped query may read;
- how `HAVING`, items and `ORDER BY` read the groups and aggregates.

All three evaluated those output expressions with the `SqlExpr` interpreter. That forced a pass
that bound branch expressions, coerced them and lowered them back to `SqlExpr` before running.

## Decision

- The binder applies the grouping name rules (`rizzdb_sql::grouping`):
  - an unqualified `GROUP BY` name that is not an input column is the one non-aggregate
    `SELECT` item with that alias;
  - an unqualified `HAVING` name is the grouped column of that name, else the one item with
    that alias.
- `WHERE`, `HAVING` and `JOIN ON` must be boolean (or `NULL`) at bind time.
- `AggregatePlan::from_bound` splits a bound grouped `SELECT` into:
  - grouping keys and deduplicated aggregate calls (`PlanAgg`) over the input scope;
  - items, `HAVING` and `ORDER BY` rewritten over the aggregate row `[groups..., aggs...]` as
    depth-0 slots.

  An input column read outside an aggregate that is not a key is rejected there.
- One executor runs the plan:
  - Column-only keys and arguments run as one plain aggregate statement, keeping key-range and
    index reads.
  - Otherwise keys and arguments are compiled once against the scan's batches (vector kernels,
    or per-row evaluation of the bound expression) and folded by the columnar `Aggregator`.
  - When the `Aggregator` does not cover a call, or `SUM` overflows `Int64`, the general
    accumulators fold instead.
  - The output expressions are evaluated as bound expressions.
- Execution consumes bound, coerced expressions; nothing lowers a `TypedExpr` back to `SqlExpr`.

## Alternatives considered

- **Keep matching `SqlExpr` text against `GROUP BY`:** the same rule stays in every executor,
  and it cannot see through aliases or coercions.
- **Group in the logical plan only (`binder.rs`):** that plan has no expression keys or
  `STRING_AGG`. Moving it there belongs to the single operator tree (ISS-d931).

## Consequences

- A new grouping rule (`GROUPING SETS`, `FILTER`, window functions) is added once, in the plan.
- A non-boolean condition fails at bind time even on an empty table, as in PostgreSQL.
- Joins with conditions the vector scan cannot split, FTS / JSON aggregate pushdown, DML
  expressions and correlated subqueries still use the `SqlExpr` interpreter. ISS-d931,
  ISS-k0cf, ISS-m34t and ISS-4k7w move them onto bound plans, and the interpreter goes with
  the last of them.
