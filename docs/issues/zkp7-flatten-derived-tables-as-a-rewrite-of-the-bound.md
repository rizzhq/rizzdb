---
id: ISS-zkp7
title: "Flatten derived tables as a rewrite of the bound statement"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-xdq4]
split-from: ISS-xdq4
created: 2026-12-14
adrs: [ADR-0074]
closed: 2026-12-14
---

# ISS-zkp7 — Flatten derived tables as a rewrite of the bound statement

## Goal

`pass_through`, `flatten_derived_select`, `rewrite_filter_expr` and `rewrite_outer_expr`
(`subquery/mod.rs`, about 700 lines) lift a simple derived table into its outer query by
renaming columns in the AST, so an outer filter reaches the base table's keys and indexes.
They are a second copy of the scoping rules.

Done when the same lifting is a rewrite of the bound statement (outer column bindings replaced
by the derived table's bound expressions, its filter conjoined, its input scope taken over),
the four AST helpers are deleted, and queries that filter or limit a derived table keep their
index and key reads (perf A/B against the previous commit, with `EXPLAIN` showing the same
access path).

## Outcome

- Flattening is a rewrite of the bound statement (`subquery/flatten.rs`, about 170 lines): the
  outer statement's columns of a derived table or single-use `WITH` item become the inner items'
  bound expressions, the inner filter is conjoined, and the inner `FROM`, joins and scope are
  taken over. It runs at every level before materialization, so nested derived tables flatten
  too. `pass_through`, `flatten_derived_select`, `rewrite_filter_expr`, `rewrite_outer_expr`,
  `projected` and their aggregate helpers are deleted; `subquery/` went from 4,481 to 3,873 lines.
- Not carried over: the AST pass-through pushed an outer filter into a grouped derived table's
  `HAVING` and an outer `LIMIT` into it. A grouped or deduplicated relation is now materialized
  and then filtered; the measured cases are not slower (below).
- Access path: a new corpus check runs `EXPLAIN ANALYZE` over a derived table, a renamed `WITH`
  item and a nested derived table and asserts the same `RowPointLookup` plan as the plain
  statement.
- Verification: pre-push (8/8) and release differentials passed; 35 derived/CTE/union/subquery
  check queries return identical rows before and after.
- Performance (callgrind, instructions per query, against ISS-xdq4): a point read through a
  derived table +21 % (81k → 99k) and a doubly nested derived table +6.5 %, from binding both
  levels before the rewrite (the AST rewrite bound only the flattened statement); against the
  milestone base `046e439` the same queries are +0.7 % and +2.9 %. A grouped derived table with
  an outer filter −2.5 %; 9 other queries within ±2 %.
- Found on the way: a `LIMIT` does not stop a primary-key range scan (3 ms for
  `WHERE id > 100 LIMIT 10` on 50,000 rows, already at the milestone base); filed as ISS-0k9k.
- ADR-0074 amended.

