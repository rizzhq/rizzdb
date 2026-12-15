---
id: ISS-a7xc
title: "Result types of COALESCE/CASE with untyped literals and of regclass casts match their values"
status: done
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
adrs: [ADR-0062]
closed: 2026-12-15
---

# ISS-a7xc — Result types of COALESCE/CASE with untyped literals and of regclass casts match their values

## Goal

Audit D3-F3/F4/F6. `coalesce('abc', 1)` and `CASE` mixing a text literal with non-text
branches are described as int8 while the rows carry text (binary clients misread them; the
vectorized path reaches an `unreachable!`), and `'missing'::regclass` is typed int8 but returns
text. When it closes, these expressions either take the type their values have or fail at bind
time as in PostgreSQL, and the description and the rows always agree.

## Outcome

Untyped string literals in `CASE`, `COALESCE`, `GREATEST` and `LEAST` take the common type of
their sibling branches and are cast to it (all-literal branches stay text), as in PostgreSQL:
`coalesce('abc', 1)` fails at execution with an invalid-value error, `coalesce('5', 1)` is int8
`5`, and the description always matches the rows. `'missing'::regclass` fails with an unknown
table error. ADR-0062 amended; regression test
`string_literal_branches_take_the_type_of_their_siblings`.
