---
id: ISS-hn93
title: "Type integer expressions and aggregates by the declared column width (int2/int4/int8) as PostgreSQL does"
status: planned
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
---

# ISS-hn93 — Type integer expressions and aggregates by the declared column width (int2/int4/int8) as PostgreSQL does

## Goal

Every integer column is `Int64` in storage and in the type system. The declared width
(`SMALLINT`/`INT` as `ColumnTypeBound`) is persisted, enforced on writes and shown in
`pg_catalog`, but expressions, `RowDescription` and aggregates use `int8` for every integer
column. PostgreSQL differs in visible ways:

- `SELECT int_col` is described as `int4` (OID 23) in PostgreSQL, `int8` (OID 20) here.
- `sum(int4)` is `int8` and `sum(int8)` is `numeric` in PostgreSQL. Here every integer `SUM` is
  `int8` and fails with `22003` past `i64` (ADR-0058, amended), so `sum(bigint_col)` differs in
  type and in totals past `i64`.
- `pg_typeof(int_col)`, `int_col + int_col` overflow at the int4 range, `avg(int4)` and casts
  follow the declared width in PostgreSQL.

Done when expression typing carries the declared width (storage stays `Int64`), results are
described with the PostgreSQL OIDs, and `SUM`/`AVG` result types follow PostgreSQL's
`pg_aggregate` rules, each checked against the reference DB; or when the compatibility review
milestone records a decision not to.
