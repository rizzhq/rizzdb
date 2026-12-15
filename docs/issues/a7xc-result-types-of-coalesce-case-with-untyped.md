---
id: ISS-a7xc
title: "Result types of COALESCE/CASE with untyped literals and of regclass casts match their values"
status: in-progress
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
adrs: [ADR-0062]
---

# ISS-a7xc — Result types of COALESCE/CASE with untyped literals and of regclass casts match their values

## Goal

Audit D3-F3/F4/F6. `coalesce('abc', 1)` and `CASE` mixing a text literal with non-text
branches are described as int8 while the rows carry text (binary clients misread them; the
vectorized path reaches an `unreachable!`), and `'missing'::regclass` is typed int8 but returns
text. When it closes, these expressions either take the type their values have or fail at bind
time as in PostgreSQL, and the description and the rows always agree.
