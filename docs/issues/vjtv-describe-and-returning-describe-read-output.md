---
id: ISS-vjtv
title: "DESCRIBE and RETURNING describe read output types from the bound plan"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-1mda]
created: 2026-12-14
---

# ISS-vjtv — DESCRIBE and RETURNING describe read output types from the bound plan

## Goal

`describe.rs` (1,179 LOC) re-derives output column names and types for prepared statements,
`RETURNING`, and wildcards with its own scope and type rules, so `DESCRIBE`/pgwire
`RowDescription` can disagree with what execution returns (the `NATURAL JOIN` and
`RETURNING *` cases in `ISS-4dv9` are instances).

When this issue closes, statement description (prepared `Describe`, `RETURNING`, wildcard
expansion, parameter types) reads names and types from the bound plan produced by `SqlBinder` +
`TypeCoercer`, as DuckDB does from `BoundStatement::types`; `describe.rs` keeps only the
non-query statements it must handle itself, and a property test asserts that described types
equal executed result types over the SQL logic test corpora.
