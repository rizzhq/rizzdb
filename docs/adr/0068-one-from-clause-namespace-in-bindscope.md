# ADR-0068 — One FROM-clause namespace in BindScope

- **Status:** accepted
- **Created:** 2026-12-14
- **Amends:** [ADR-0052](0052-sql-full-text-search-predicates-and-bm25-ranking.md), [ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md)
- **Amended by:** [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)
- **Related:** [ADR-0069](0069-one-bound-aggregate-plan-for-grouped-selects.md), [ADR-0076](0076-column-names-of-the-parsed-ast-are-resolved-only.md)

## Context

The scoping rules of a query's `FROM` clause decide what each column name means. They cover
`NATURAL JOIN` common columns and their shadowing, what `ON` can see, the right side of a
`LEFT SEMI` / `LEFT ANTI` join disappearing after the join, `*` and `t.*`, and the qualifier of
a table, derived table or CTE. These rules were written out separately in the IR binder
(`SqlBinder`), the logical binder (`binder.rs`), the statement describer, the branch-coercion
pass, the expression evaluator, and the subquery code. Audits found each new rule broken in
each copy in turn. Two copies also disagreed:
- an ambiguous `NATURAL` column was an error in one and silently shadowed in another;
- one copy dropped the right common column so that `r.id` no longer resolved.

## Decision

- `rizzdb_sql::BindScope` is the namespace: an ordered list of qualified, typed slots, each
  with a shadow flag. It is the one implementation of the rules:
  - `push_item` appends a `FROM` item;
  - `push_join` appends a join's right side and, for `NATURAL`, returns the common
    `(left, right)` slots, shadows the right ones, and rejects a common name that is ambiguous
    on the left or a pair whose types do not compare;
  - `close_join` drops the right side of `SEMI` / `ANTI` after `ON` was bound;
  - `star` / `qualified_star` expand wildcards;
  - `resolve_local` resolves a reference: qualified matches its qualifier, shadowed columns
    included; unqualified matches any non-shadowed column; more than one match is ambiguous.
- `resolve_named` / `resolve_flat` apply the same reference rule to flat schemas without
  building a scope, for evaluators that keep `(name, qualifier)` metadata.
- `TableRef::qualifier` is the one rule for an item's qualifier (alias, else the bare name).
- Every binder, describer and evaluator builds its namespace through these calls.
  `cargo xtask check-disallowed` (scope rules) reports any other use of a join's `.natural`
  flag (outside a `push_join` argument or an AST copy) and any use of `natural_shadow` outside
  `ir.rs`, unless it carries a `// scope: <why>` marker.

## Alternatives considered

- **A namespace per consumer with shared tests:** the audits showed tests do not keep
  independent copies in step; each new rule must still be written once per copy.
- **Bind once and pass bound plans everywhere now:** this is the end state, but the expression
  evaluator and the correlated-subquery interpreter still consume the AST. Sharing the namespace
  first removes the rule copies without waiting for the remaining executor rewrites.

## Consequences

- A new scoping rule (`USING`, `RIGHT` / `FULL` joins, `LATERAL`) is added once, in
  `BindScope`, and every consumer gets it.
- `NATURAL JOIN` with a common name that appears twice on the left is now rejected by every
  path, as in PostgreSQL.
- The expression evaluator's join still leaves the right common columns out of its flat
  output, so `r.id` after a `NATURAL JOIN` resolves only on the bound paths. The correlated
  interpreter's name-list walkers (inner and outer classification) remain. Both go away with
  their rewrites.
- `tests/pg_regress/scoping.sql` checks the rules against live PostgreSQL, and
  `rizzdb-query` `sql::scope_table` checks `SEMI` / `ANTI` joins and statement descriptions.

## Amendments

### 2026-12-14

Statement description binds through the same `SqlBinder` + `TypeCoercer` as execution
instead of re-deriving names and types:
- a query's columns (prepared `Describe`, `EXPLAIN`, `INSERT ... SELECT`, CTEs and derived
  tables included) are the bound plan's `output_schema`;
- parameter types are inferred while binding: the rules that a bare `$n` takes the type of its
  comparison peer, `Bool` under `AND` / `OR` / `NOT` / a searched `WHEN`, `Text` for `LIKE`
  operands and text functions, `Int64` for `LIMIT` / `OFFSET`, and each scalar function's
  signature (`infer_func_params`) live in `ir.rs` only;
- `RETURNING` and DML assignment / filter expressions bind against the target table's
  `BindScope`.

The describer's own scope building and expression walker are gone. Aggregate columns are now
described with the names execution returns (`count(*)`, `sum(val)`), not `count` / `sum`. The
SQL logic test runner asserts, for every query in the corpora, that the description equals the
executed result's names and types.

### 2026-12-14

The primary-key shortcuts for prepared statements (point read, `IN` list, key range) keep
their shape analysis on the parsed statement, which happens once at prepare time without a
catalog, but no longer resolve names themselves. `rizzdb_sql::key_lookup` holds the shape
and resolves its column references at execution with the binder's rules: `resolve_named` for
a column under the table's qualifier, and the binder's `ORDER BY` rule (an unqualified name
names an output column first, `order_output_hits`). A reference that does not resolve, or a
column that is not the key, sends the statement down the full path, which reports the error.
Binding the statement for each execution instead was rejected: it would add the binder's cost
to every ad hoc point read, which the shortcut exists to avoid.

### 2026-12-15 — [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)

Deletes legacy `binder.rs`, AST evaluators, and `rizzdb_sql::key_lookup` once all execution routes through `rizzdb-exec`.
