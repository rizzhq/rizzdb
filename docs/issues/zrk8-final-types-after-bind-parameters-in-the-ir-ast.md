---
id: ISS-zrk8
title: "Final types after bind, parameters in the IR, AST private to rizzdb-sql"
status: done
priority: P1
milestone: MS-0038
depends: []
created: 2026-12-15
adrs: [ADR-0079, ADR-0084]
closed: 2026-12-15
---

# ISS-zrk8 — Final types after bind, parameters in the IR, AST private to rizzdb-sql

## Goal

Result types are corrected from runtime values (`reconcile_*`), parameters are substituted into a cloned AST on every execution, and about 30 functions outside `rizzdb-sql` still take the AST. Make every bound expression carry a concrete type, keep parameters as `Param` nodes so a statement binds once, and stop exporting the AST ([target architecture](../target-architecture.md) principles 1 and 2).

## Behavior

The new engine (`rizzdb-exec`) consumes this; the old engine keeps its routes until the switch
(`ISS-zsh6`), where only P0 defects are fixed.

- **Parse once, bind once.** `rizzdb_sql::parse(sql) -> Parsed` (opaque; `param_count`,
  `returns_rows`, `kind`) and `rizzdb_sql::bind(&Parsed, catalog, param_hints) ->
  BoundStatement`. A `SELECT` binds to `BoundStatement::Query(BoundQuery)`: the coerced
  `BoundSelect` with parameters kept as `Param` nodes, the final parameter types
  (`params: Vec<DataType>`) and the output columns. Other statements bind to
  `BoundStatement::Other(kind)` until their slices give them a bound form.
- **Types are final after bind.** `bind` resolves what the coercion pass leaves open, as
  PostgreSQL does: an untyped `NULL` or string literal and a parameter no context types become
  `Text`; a parameter typed by its context takes that type. Every node of the result then has a
  concrete type (`TypedExpr::final_type() -> DataType`), checked by `check_final_types`; a node
  that stays untyped is a bind error (`could not determine the type of …`), never a runtime
  repair.
- **One description.** `BoundQuery::columns` is the statement's description: under the type
  oracle (feature `testing`), every row-returning `SELECT` that executes is also bound once
  through `bind` with the parameter types its values imply, and its columns must equal the
  described columns and pass `check_final_types`, or the statement panics with its SQL.
- **AST behind one module.** The parser's types live in `rizzdb_sql::ast` and are no longer
  re-exported at the crate root or by `rizzdb-query`'s public API. `cargo xtask
  check-disallowed` rejects `rizzdb_sql::ast` outside `rizzdb-sql` and the old engine
  (`rizzdb-query`, removed at the switch). The facade recognizes transaction control through
  `Parsed::kind`, not the AST.

## Tests

- `rizzdb-sql` unit tests: literals, `NULL`, parameters typed by comparison, `IN`, `CASE`
  branches, arithmetic and function arguments; untyped parameters and `NULL`s resolve to `Text`;
  `check_final_types` rejects a node left `Unknown`; a statement binds once and its `Param`
  nodes keep their indexes.
- Every SQL test, SLT and differential (debug and release) runs under the extended type oracle.
- `cargo xtask check-disallowed` fixture tests for the AST boundary.

## Outcome

Delivered as specified (ADR-0079 and ADR-0084 amended; `docs/architecture.md` updated):

- `rizzdb_sql::{parse, bind}` and `Parsed`, `StatementKind`, `BoundStatement`, `BoundQuery`
  (`crates/rizzdb-sql/src/bound.rs`): a `SELECT` binds once with `Param` nodes, untyped
  parameters and `NULL`s resolved by context or to `Text`, and `check_final_types` over every
  node and output column. Six unit tests.
- The type oracle binds every executed `SELECT` once more through `bind`. On its first run it
  found one class: a `UNION` arm whose decimal has the column's scale but a lower precision kept
  its narrower type (4 tests, e.g. `SELECT 1 UNION SELECT 1.0`). Fixed on the bind-once path by
  an explicit cast. After that: `rizzdb-query` 243/243, the push workspace suite 1,618/1,618,
  and the release differentials 356/356 agree.
- The parser's types are only `rizzdb_sql::ast` (hidden). `rizzdb-query` no longer re-exports
  them, the facade matches `StatementKind`, and the `ast-module` rule of `cargo xtask
  check-disallowed` (fixture 4/4) rejects the path outside `rizzdb-sql` and `rizzdb-query`.

Not done here, by the milestone's design: the old engine still substitutes parameters into the
AST, still runs `reconcile_*` and still reads the AST. Its routes are deleted at the switch
(`ISS-zsh6`, which now lists `reconcile_*` and the allowlist entry). Only `SELECT` has a bound
form; DML gets one in `ISS-b98m`.
