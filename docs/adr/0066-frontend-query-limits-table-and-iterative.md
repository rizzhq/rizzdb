---
id: ADR-0066
title: "Frontend query limits table and iterative SqlExpr drop"
status: accepted
created: 2026-12-14
issues: [ISS-w8pv]
---

# ADR-0066 — Frontend query limits table and iterative SqlExpr drop

## Context

Blind audits kept finding stack overflows and quadratic blowups in the SQL frontend one construct
at a time (array casts, height across subqueries, thousands of CTEs, chained semi joins,
repeated `RETURNING *`). Each fix added one more `if n > MAX_X` with its own wording in the
lexer, parser, binder, describer or executor, so a new construct had no single place that said
which bounds exist, and the same limit was compared with `>` in one file and `>=` in another.

## Decision

- `crates/rizzdb-sql/src/limits.rs` holds the frontend's limits as one enum, `Limit`
  (tokens, identifier bytes, parameter index, expression depth, tree height, arithmetic chain,
  AST nodes, columns, table constraints, CTEs, joins per `FROM`). `Limit::max` is the table;
  `Limit::check(n, subject)` is the only comparison and words every error the same way
  ("{subject} exceeds maximum {what} ({max})", `InvalidQuery`).
- Production code in `rizzdb-sql`, `rizzdb-query` and `rizzdb-server` never names a `MAX_*`
  limit constant outside `limits.rs`; `cargo xtask check-disallowed` enforces it. The
  constants stay public in `rizzdb_sql::limits` for tests.
- `SqlExpr` drops its tree with an explicit stack, so a tree's drop does not recurse however
  tall the tree is. Subqueries drop as their own trees; their nesting is bounded by
  `Limit::ExprDepth`.
- `LogicalPlan` keeps its derived drop: it is built from a bound statement whose joins are
  bounded by `Limit::Joins`, and every pass over it (the rewrite passes, physical planning)
  recurses through the same depth, so an iterative drop would not raise the bound.
- `combine_conjuncts` has one implementation (`rizzdb_sql`), which builds balanced trees.

## Alternatives considered

- **A per-statement guard object threaded through every walker:** heavier, and the walkers
  that remain are slated for deletion by the single binder; the table bounds their input.
- **Iterative drop for `LogicalPlan` too:** `Drop` on an enum forbids moving fields out by
  pattern, which every rewrite pass does; it buys nothing while the passes recurse.

## Consequences

A new syntactic construct adds a variant to `Limit` (and a row to its sweep test) instead of a
local `if`. Errors from different limits read alike. If a future pass builds plans deeper than
SQL input allows, plan drop and the passes need an explicit stack together.
