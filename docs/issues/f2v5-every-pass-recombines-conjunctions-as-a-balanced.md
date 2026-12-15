---
id: ISS-f2v5
title: "Every pass recombines conjunctions as a balanced tree"
status: done
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
closed: 2026-12-15
---

# ISS-f2v5 — Every pass recombines conjunctions as a balanced tree

## Goal

Audit D1-F3. Several passes split a `WHERE` into conjuncts and rejoin them with
`reduce(And)`, a left-deep tree as deep as the list is long. A table scan with 6,000
`id <> k` conjuncts (within `Limit::AstNodes`) overflows the stack in `simplify_expr` and
aborts the server. When it closes, one balanced combiner in `rizzdb-sql` rejoins conjuncts on
every path and a regression test covers scan, key lookup, aggregate, join and derived table.

## Outcome

One balanced combiner, `rizzdb_sql::combine_typed_conjuncts`, rejoins conjuncts on every path
(`json_pushdown`, `vec_expr`, `fts_pushdown`, the bound subquery executor, facet plans,
decorrelation, the join tree); the two local `And` folds are removed. 6,000 conjuncts now run
on scan, key lookup, aggregate, join and derived-table shapes. Regression test
`long_conjunctions_stay_balanced_on_every_path` (aborts with SIGABRT without the fix).
