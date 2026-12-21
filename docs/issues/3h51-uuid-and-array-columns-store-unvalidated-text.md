---
id: ISS-3h51
title: "UUID and array columns store unvalidated text from non-literal expressions and bypass key uniqueness"
status: planned
priority: P0
depends: []
created: 2026-12-21
---

# ISS-3h51 — UUID and array columns store unvalidated text from non-literal expressions and bypass key uniqueness

## Goal

Reported as finding 6 of the [2026-12-21 review](../reviews/2026-12-21-claude.md).

Only bare literals and `COPY` go through the input function of `uuid` and array types. Any
text-typed expression — `INSERT ... SELECT` from a text column, `'x' || 'y'`, `upper(..)`, a
`$1::text` parameter, `UPDATE ... SET col = <text expr>` — is stored verbatim
(`crates/rizzdb-core/src/types.rs:2357` `admits`, `types.rs:4467-4470`,
`crates/rizzdb-exec/src/dml.rs:1165-1203`, `crates/rizzdb-sql/src/bound.rs:751-786`). A
`uuid PRIMARY KEY` then holds the same UUID twice (upper and lower case) plus
`'definitely not a uuid'`; `WHERE id = '<canonical>'` finds one of the two rows and psycopg
cannot decode the column. `ARRAY[1,2] || 3` yields text `{1,2}3`, so
`UPDATE t SET xs = xs || 4` stores `{1,2,3}4` in an `int[]` and later `unnest` /
`array_length` / `ANY` over the table fail with `malformed array literal`. Other types
(varchar, numeric, smallint, date, bool, jsonb, bytea) are enforced on the same paths.

Reproducers:
[`SQL-uuid-array-unvalidated-text.sql`](../reviews/2026-12-21-claude/SQL-uuid-array-unvalidated-text.sql),
[`SQL-uuid-array-unvalidated-text.py`](../reviews/2026-12-21-claude/SQL-uuid-array-unvalidated-text.py).

When this closes: every write path coerces a value to the column type through the type's input
function (or rejects it with `22P02`), `array || element` is typed as an array, existing invalid
values are detected by `VERIFY DATABASE`, and the type-agreement oracle covers non-literal
expressions for every column type.
