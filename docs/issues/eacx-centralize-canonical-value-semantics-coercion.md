---
id: ISS-eacx
title: "Centralize canonical value semantics, coercion rules, and cast registry"
status: planned
priority: P1
milestone: MS-0029
depends: []
created: 2026-12-13
---

# ISS-eacx — Centralize canonical value semantics, coercion rules, and cast registry

## Goal

During `MS-0028`, `crates/rizzdb-core/src/types.rs` changed in 10 commits and repeated SQL P0s
stemmed from divergent `Decimal`/`Float64`/`Int64` equality/hashing, `NaN`/`-0.0` handling,
`select_common_type` rules (`UNION`, `CASE`, `COALESCE`, `NULLIF`, `IN`, `ARRAY`), and split
scalar vs. array cast implementations (`eval_cast` vs. parser-emitted `PG_CAST_ARRAY`).

Centralize all value comparison/hashing/ordering, common-type coercion, and scalar/array casting
into a single canonical contract in `rizzdb-core` / `rizzdb-sql`:

- Provide one canonical `select_common_type` / `BinaryTypeCoercer` table aligned with PostgreSQL
  (`refs/postgres/src/backend/parser/parse_coerce.c` and
  `refs/datafusion/datafusion/expr-common/src/type_coercion/binary.rs`).
- Provide a single cast registry including generic recursive `ARRAY` element casting
  (`refs/duckdb/src/function/cast/default_casts.cpp`) so parser-specific array-cast shims are
  retired.
- Consolidate canonical numeric equality, ordering, and hashing (`Decimal` / `Float64` / `Int64`,
  `NaN`, `-0.0`) so `GROUP BY`, `DISTINCT`, `UNION`, `IN`, `JOIN`, and `JsonBitmap` all invoke
  the same primitives, enforced by an `xtask` rule disallowing ad-hoc lossy conversions in higher
  crates.
