---
id: ISS-hn93
title: "Type integer expressions and aggregates by the declared column width (int2/int4/int8) as PostgreSQL does"
status: done
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
adrs: [ADR-0026, ADR-0058]
closed: 2026-12-20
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

## Outcome

Implemented native narrow numeric types (`Int16`/`SMALLINT`/`INT2`, `Int32`/`INT`/`INTEGER`/`INT4`,
`Int64`/`BIGINT`/`INT8`, `Float32`/`REAL`/`FLOAT4`) end-to-end across storage, codecs, keys, LSM
column blocks, SQL expression typing, execution kernels, aggregates, `pg_catalog`, and `pgwire`
(Level 2, replacing `ColumnTypeBound::{SmallInt, Int}`):

- **Core, WAL, keys, and LSM column blocks (`ADR-0026`, amended):** Added `PhysicalType::{I16, I32, F32}`,
  `Value::{Int16, Int32, Float32}`, `ColumnVec::{Int16, Int32, Float32}`, row codec value tags
  `14`/`15`/`16` and type tags `9`/`10`/`11`, 2B/4B big-endian PK/ordered-index key encodings,
  `Encoding::Float32 = 14`, `ZoneValue::{Int16, Int32, Float32}`, and `I16`/`I32` support in
  `For`/`Dict`/`Rle`/`Delta2` column-block encodings.
- **SQL typing, operators, aggregates, and `pg_typeof` (`ADR-0058`, amended):** Integer literals in
  `i32::MIN..=i32::MAX` type as `Int32` (larger fitting `i64` as `Int64`); arithmetic preserves
  same-width types with checked `22003` overflow and widens mixed widths (`int*`/`numeric` +
  `float4` -> `float8`); `SUM(Int16/Int32/Int64) -> Int64` (checked `i128` accumulation, `22003` on
  overflow — deliberate `keep`), `SUM(Float32) -> Float32`, `AVG(Int*/Float*) -> Float64`,
  `AVG(Decimal) -> Decimal`; added `pg_typeof(...)` with strict argument evaluation; added
  cross-width integer foreign keys (`SMALLINT REFERENCES BIGINT`, etc.) and cross-width integer
  equi-joins; emitted PostgreSQL wire OIDs `21`/`23`/`20`/`700`/`701` with 2B/4B/8B binary
  parameters and results.
- **Verification:** Added `tests/pg_regress/{int2.sql, int4.sql, float4.sql}` and
  `pgwire_narrow_numeric_oids_binary_pg_typeof_and_reopen`; verified `verify-pg-compat.py`
  (3,700 passed, 0 failed vs PostgreSQL 19.0), `verify-orm-compat.py` (317 passed, 0 failed), and
  `scripts/check-closeout.py --pre-push`.

