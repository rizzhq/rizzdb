---
id: ADR-0074
title: "Correlated subqueries run from their one bound statement"
status: accepted
created: 2026-12-14
issues: [ISS-4k7w]
---

# ADR-0074 — Correlated subqueries run from their one bound statement

## Context

A statement whose expression subquery reads the outer row ran on its own interpreter. For each
outer row it substituted the outer values into the subquery's AST and ran the rewritten
statement. To know which names were outer, it classified column references with its own
string-level scope walkers (`FROM` items, CTEs, join `ON` scopes, shadowing). It also checked
outer aggregates and re-inferred the subquery's types itself. That was a third execution
path with its own scoping, typing, budgeting and cancellation. Every scoping rule that the
binder learned (sibling CTEs, derived tables, `NATURAL`, semi joins) had to be relearned
there, and audits kept finding the two copies apart.

## Decision

- A correlated statement is bound once by `SqlBinder`. Its outer references are the
  binder's `depth > 0` column bindings. A subquery's `outer_refs` lists those it reads.
- The executor runs a bound statement over its input rows:
  - **Input:** one base table is scanned under the `WHERE` conjuncts that lower to the plain
    plan, with outer columns standing in as literals and arithmetic over literals folded, so
    key and index reads apply (`j.id = i.id + 1` is a key lookup). Only the columns the
    statement reads are scanned. Any other
    `FROM` runs as a statement, once when nothing in it reads the outer row. A derived table or
    table function that reads the outer row runs under it and is registered for that run.
  - **Everything after `FROM`:** the remaining `WHERE`, grouping (`AggregatePlan`), `HAVING`,
    items, `DISTINCT`, `ORDER BY`, `OFFSET` and `LIMIT`. All of it is evaluated as
    `TypedExpr` against the row and the stack of outer rows.
  - **Lazy evaluation:** `CASE`, `AND`, `OR` and `COALESCE` run a subquery only when its branch
    is reached.
- A subquery runs once per distinct value of the outer columns it reads. Its rows are kept
  under its address, the `WITH` registration it ran under, and those values. Rows read under
  a `WITH` item that reads the outer row are never reused for another outer row.
- The binder owns the rules that used to live in the interpreter:
  - `LIMIT` / `OFFSET` expressions are bound (`limit_expr`, `offset_expr`);
  - a subquery in a grouped statement may read only grouped columns of it;
  - an aggregate whose argument reads only outer columns is rejected before execution.
- Hash decorrelation (`decorrelate.rs`) still runs first for the shapes it unnests.

## Alternatives considered

- **General decorrelation into dependent joins (DuckDB `flatten_dependent_join`):** this
  covers every shape with one join operator, but needs joins over arbitrary inputs inside
  the operator tree, which correlated inputs do not have yet. Per-key evaluation with
  memoization is bounded by the number of distinct outer keys and reuses the existing
  operators. Hash decorrelation already covers the common `EXISTS` / `IN` / scalar-aggregate
  shapes.
- **Keep AST substitution and share only the scope code:** substituting values into the AST
  still re-binds and re-types the subquery for each outer row, so typing could still diverge.

## Consequences

- `correlated.rs` (3,230 lines) is deleted. The executor is about 1,000 lines and has no
  scope or typing rule of its own.
- A subquery's rows are charged to the query budget and cancellation is checked per row,
  like the other operators.
- A join `ON` condition that reads the outer row makes the executor read each relation of
  that `FROM` whole and join them itself, slot by slot as the binder lays the joined scope
  out.
