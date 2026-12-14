---
id: ADR-0071
title: "FTS and JSON pushdowns are lazy virtual tables under the typed operators"
status: accepted
created: 2026-12-14
issues: [ISS-k0cf, ISS-ft80]
---

# ADR-0071 — FTS and JSON pushdowns are lazy virtual tables under the typed operators

- **Related:** ADR-0049, ADR-0052, ADR-0062, ADR-0069, ADR-0070

## Context

Full-text search (`fts_match`, `MATCH ... AGAINST`, `bm25()`, ADR-0052) and JSON path pushdown
(shredded subcolumns, `JsonBitmap` candidates, ordered top-N walks, ADR-0049) each had their own
executor. Each read its rows, then ran its own loop that evaluated the raw statement through
the `SqlExpr` interpreter. A resolver hook intercepted the FTS calls or JSON extractors in that
loop. There were separate loops for scan, aggregate, top-K page and top-N page. So filtering,
projection, grouping, ordering and paging were implemented four more times, apart from the
typed operators (ADR-0069, ADR-0070), and they drifted from them in typing, naming and memory
accounting.

## Decision

A pushdown is a scan. It produces the statement's columns of its one table, plus one computed
column per pushed expression:
- a `Bool` per full-text match spec;
- a `Float64` per BM25 spec;
- the extracted value per JSON path projection.

The statement is rewritten to read those columns:
- every pushed call becomes a reference to its computed column, or a constant for a `NULL`
  query;
- wildcards list the table's live columns;
- `WHERE` keeps only what the pushdown did not apply.

The rewritten statement then runs on the typed operators over a `VirtualReader`. There the
pushdown is a lazy virtual table: it shadows the base table's name, has the base columns with
the same ids plus the computed ones, and has no key and no index. Its batches are produced on
demand by the pushdown (`LazySource`), in bounded chunks, with cancellation checked per chunk.

Top-K / top-N pages are selected by the index walk; the outer statement sorts the page again
and skips no rows (`OFFSET` is consumed by the walk). Computed columns have names no SQL
identifier can spell.

## Alternatives considered

- **Materialize the pushdown into a derived table:** simplest, but holds every row of a
  scan or aggregate input in memory, where the lazy table streams.
- **A batch-source variant of the scan plan:** the vector scan and aggregate executors would
  each need a second entry, and the binder would still need the computed columns in a
  catalog; the virtual table gives both through the one `Reader` seam.
- **Typed resolver hooks over `TypedExpr`:** keeps a per-path evaluation loop, which is what
  this removes.

## Consequences

- FTS and JSON statements get the typed operators' semantics for everything above the scan:
  coercion, `GROUP BY` / `HAVING`, `DISTINCT`, ordering, memory accounting, streaming.
- The pushdown planners keep deciding what to push and how to read; they no longer compute
  output schemas or evaluate expressions.
- A pushed scan is read whole: a virtual table serves no key, index or row-id read.
- Top-K / top-N pages are re-sorted by the full `ORDER BY`; rows equal on every key may come
  out in a different order than the index walk produced (SQL leaves it unspecified).

## Amendments

### 2026-12-14, ISS-ft80

The pushdowns are planned and rewritten on the bound statement, not on the parsed one:
- The FTS and JSON planners read `TypedExpr` calls, conjuncts and column bindings. A column is
  a depth-0 binding whose slot names a live column of the table; no name is resolved again.
- The rewrite replaces each pushed call by a binding to a new input slot after the table's live
  columns, and appends those slots to the statement's input scope. The virtual table's live
  columns list the computed columns in the same order, so the bound statement runs on it as is.
- The executor that runs any bound statement (`exec_bound_select`) tries the FTS pushdown,
  then the JSON one, before the join tree, the plain plan and the typed operators. A statement
  that reaches it is never parsed or bound again.
- The physical-optimizer rules take the bound statement. The FTS rule is gone: the FTS
  planner is the only place that decides an FTS plan.
- When a clause of the statement holds a subquery, the scan reads every live column, since an
  outer reference may read any of them.
