---
id: ADR-0074
title: "Correlated subqueries run from their one bound statement"
status: accepted
created: 2026-12-14
issues: [ISS-4k7w, ISS-xdq4, ISS-zkp7]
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

## Amendments

### 2026-12-14, ISS-xdq4

Materialization runs from the bound statement too. Before, `WITH` items, derived tables,
table functions and uncorrelated expression subqueries were run by rewriting the SQL AST
(`materialize_expr`, `materialize_table_ref`, `resolve_table_column_aliases`), which kept its
own column-alias and scoping rules.

- A statement with subqueries is bound once. `WITH` items, derived tables and table functions
  are run from their bound statements and registered as relations under the names and types
  the binder exposed (`BoundFrom::Subquery::columns`, the `WITH` alias list); a renamed
  `WITH` item shares the rows it already holds.
- An uncorrelated expression subquery runs once and its result is placed into the bound
  statement as a literal or an `InValueSet`, so the statement then runs on the plain path.
- `LIMIT` / `OFFSET` are folded to counts once they hold no subquery. The binder rejects a
  column or aggregate of the statement's own level in them, and an alias list longer than
  its item's columns (a shorter list renames the leading columns), as PostgreSQL does.
- The binder resolves the JSON dot-path sugar (`col.key`) of ADR-0049 at every level, so a
  subquery no longer needs an AST rewrite for it.

### 2026-12-14, ISS-zkp7

Flattening a derived table or single-use `WITH` item into its outer statement is a rewrite of
the bound statement (`subquery/flatten.rs`), no longer of the SQL AST. The outer statement's
columns of the relation are replaced by the inner items' bound expressions, the inner filter
is conjoined with the outer one, and the inner `FROM`, joins and scope are taken over, so the
outer filter reaches the base table's keys and indexes. It applies at every level, before
the relation would be materialized, when the inner statement reads no outer row, has a `FROM`
and does not group, aggregate, deduplicate, order or cut its rows, and the outer statement has
no join, `UNION`, subquery or full-text predicate. A grouped or deduplicated relation is
materialized and the outer statement filters, orders and limits its rows; pushing an outer
filter into its `HAVING` is not done.
