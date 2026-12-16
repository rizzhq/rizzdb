---
id: ADR-0076
title: "Column names of the parsed AST are resolved only in rizzdb-sql"
status: accepted
created: 2026-12-15
issues: [ISS-hdw2, ISS-zsh6]
---

# ADR-0076 — Column names of the parsed AST are resolved only in rizzdb-sql

## Context

Each scoping rule of the SQL frontend (`NATURAL` and `SEMI`/`ANTI` joins, `WITH` items, derived
tables, `*`, aliases, `EXCLUDED`, JSON dot paths) used to have several copies: the binder, the
metadata describer, the correlated-subquery and derived-table rewrites, the DML validators, the
primary-key and DML fast paths. Each copy grew by reading `ColRef` names out of the parsed AST
(`SqlExpr`, `SelectItem`, `OrderTarget`), and blind audits found the same rule broken in one copy
after another. `MS-0032` moved every one of them onto the binder's result (`ADR-0062`,
`ADR-0068`, `ADR-0073`, `ADR-0074`); review alone cannot keep a new copy from appearing.

## Decision

- Column names of the parsed AST are resolved only in `rizzdb-sql`: by `SqlBinder` and the
  `BindScope` namespace, the row binder (`row_bind`) for DML expressions, and the
  shape-plus-binder-rule analyses that sit next to them (`key_lookup`).
- Every other crate binds the statement and reads the bound plan (`BoundSelect`, `TypedExpr`
  slots, `BoundRowExpr` inputs, output schemas).
- `cargo xtask check-disallowed` (`ast-names`, fixture `tests/fixtures/ast/names.rs`) reports,
  in production code outside `rizzdb-sql`, any pattern or construction of `SqlExpr::Column`,
  `SelectItem::{Column, QualifiedWildcard, Agg}` or `OrderTarget::{Col, Agg}` whose payload is
  more than `_`/`..`, and any `.column_aliases` read. A site that only builds a statement for
  the binder, estimates its size, or copies a reference unread carries `// ast: <why>`.

## Alternatives considered

- **Make the parser AST private to `rizzdb-sql`:** the strongest guarantee, but `rizzdb-query`
  still builds statements (DML target scans, decorrelation), substitutes parameters and
  estimates statement sizes over the AST; hiding it would first need constructors and visitors
  for each of those in `rizzdb-sql`. The lint gets the same guarantee for reads now.
- **Lint any use of `ColRef`:** reports every construction and import too, so most markers would
  say nothing; the patterns above are where a name is read.

## Consequences

- A new SQL feature that needs a name rule adds it to the binder once; the lint fails a second
  copy at push time.
- The markers name the remaining structural AST uses (statement construction, size estimates,
  parameter substitution, the catalog OID literal shim); the shim goes when untyped literals
  take the other operand's type.
- The lint matches token patterns, not types: a name read through a helper that hides these
  patterns (a method on `ColRef` called elsewhere) is not caught; review keeps that rare.

## Amendments

### 2026-12-16, ISS-zsh6

The `ast-names` check and its `// ast:` markers are deleted. The syntax tree is now private to
`rizzdb-sql` (ADR-0079 amendment of the same date): no other crate can name `SqlExpr`,
`SelectItem` or `OrderTarget`, so the compiler enforces what the check approximated. Names are
still resolved only by the binder.
