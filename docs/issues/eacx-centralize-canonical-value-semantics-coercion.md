---
id: ISS-eacx
title: "Centralize canonical value semantics, coercion rules, and cast registry"
status: done
priority: P1
milestone: MS-0029
depends: []
created: 2026-12-13
closed: 2026-12-14
adrs: [ADR-0062]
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

## Behavior

1. **Canonical semantics module (`crates/rizzdb-core/src/semantics.rs`, re-exported from `rizzdb-core`):**
   - **`SqlSetKey(pub Value)`:** Single canonical `PartialEq`/`Eq`/`Hash` wrapper backed by
     `Value::sql_set_eq` / `Value::sql_set_hash` (`1 == 1.0 == 1.00`, `-0.0 == 0.0`, `NaN == NaN`,
     `NULL == NULL`, `Date == Timestamp` at midnight). Replaces duplicate wrappers (`HashedValue`
     in `rizzdb-sql/src/parser.rs`, `SqlSetValue` in `rizzdb-query/src/sql/expr_eval.rs`).
   - **`BinaryTypeCoercer` & `select_common_type` / `select_common_type_opt`:** Single canonical
     coercion table aligned with PostgreSQL (`parse_coerce.c`) and DataFusion
     (`type_coercion/binary.rs`) for `common_type`, `comparison_type`, `arithmetic_type`,
     `nullif_type`, and multi-branch `CASE`/`COALESCE`/`GREATEST`/`LEAST`/`UNION`/`IN`/`ARRAY`
     resolution. Consumed by `rizzdb-sql/src/describe.rs`, `rizzdb-query/src/sql/expr_eval.rs`,
     and `rizzdb-query/src/sql/subquery.rs`.
   - **`CastTarget`, `CastContext`, `CastRegistry`:** Single canonical cast registry handling all
     scalar `DataType` casts + `ColumnTypeBound`, bare `UnboundedNumeric`, and generic recursive
     `Array(Box<CastTarget>)` casting (1D and nested multi-dimensional arrays, honoring
     `max_string_bytes`, cancellation, and memory-budget callbacks). Retires `eval_cast`,
     `eval_pg_cast_array`, and parser-emitted `PG_CAST_ARRAY` / `PG_CAST_ARRAY_NUMERIC` /
     `PG_CAST_NUMERIC` shims across `rizzdb-sql` and `rizzdb-query`.
   - **Numeric consistency:** Preserves `ADR-0010` PostgreSQL total order (`NaN == NaN`, `NaN > finite`)
     in `Value::sql_cmp_mixed` and extracts `f64_rounding_i64_range` / `i64_rounds_to_f64` to replace
     ad-hoc float/int range math in `rizzdb-index/src/json_bitmap.rs`.
2. **AST update (`rizzdb-sql`):**
   - `SqlExpr::Cast { expr: Box<SqlExpr>, target: CastTarget }` replaces separate `data_type` /
     `bound` fields and synthetic `PG_CAST_*` function nodes.
3. **Lint enforcement (`tools/xtask/src/lint.rs`):**
   - Adds a fixture-tested `canonical_semantics` rule rejecting duplicate `sql_set_eq`/`sql_set_hash`
     wrappers, legacy `PG_CAST_ARRAY`/`PG_CAST_ARRAY_NUMERIC`/`PG_CAST_NUMERIC` shims, and ad-hoc
     `Value::float(... as f64)` lossy conversions in production code outside `rizzdb-core`.

## Tests

- `rizzdb-core`:
  - Unit tests for `SqlSetKey` (`Int64`/`Decimal`/`Float64`, `-0.0`/`+0.0`, `NaN`, `Date`/`Timestamp`),
    `f64_rounding_i64_range` (below `2^53`, above `2^53`, `i64::MAX`/`i64::MIN`, `NaN`/`Inf`),
    `BinaryTypeCoercer` / `select_common_type`, and `CastRegistry::cast` (scalars, bounds,
    `UnboundedNumeric`, 1D `T[]`, `NUMERIC[]`, nested 2D `T[][]`, `NULL` vs `"NULL"`, and
    string-size/budget caps).
- `tools/xtask`:
  - Fixture unit test (`tests/fixtures/semantics/canonical.rs`) verifying `canonical_semantics` flags
    every disallowed pattern (8/8 flagged).
- Full `scripts/check-closeout.py --pre-push` (8/8 steps, 1546/1546 tests).

## Outcome

- Added `crates/rizzdb-core/src/semantics.rs` (re-exported from `rizzdb-core`) providing:
  - `SqlSetKey` (single `PartialEq`/`Eq`/`Hash` + `eq_slice`/`hash_slice` wrapper over
    `sql_set_eq`/`sql_set_hash`), replacing `HashedValue` in `rizzdb-sql`, `SqlSetValue` in
    `rizzdb-query/src/sql/expr_eval.rs`, and raw calls in `rizzdb-query/src/sql/mod.rs`.
  - `f64_rounding_i64_range` and `i64_rounds_to_f64`, replacing ad-hoc IEEE-754 integer range math
    in `crates/rizzdb-index/src/json_bitmap.rs`.
  - `BinaryTypeCoercer`, `select_common_type`, and `select_common_type_opt`, consumed by
    `rizzdb-sql/src/describe.rs` and `rizzdb-query/src/sql/expr_eval.rs`.
  - `CastTarget`, `CastContext`, `CastRegistry`, `format_pg_array_element`, and
    `parse_pg_array_elements` supporting scalars, bounds, `UnboundedNumeric`, and arbitrary-depth
    recursive `Array(Box<CastTarget>)` casting with cancellation and memory-budget callbacks.
- Updated `SqlExpr::Cast` in `crates/rizzdb-sql/src/parser.rs` to carry `CastTarget` directly and
  retired all `PG_CAST_ARRAY`, `PG_CAST_ARRAY_NUMERIC`, and `PG_CAST_NUMERIC` synthetic function
  shims across `rizzdb-sql` and `rizzdb-query`.
- Added fixture-tested `canonical_semantics` lint rule in `tools/xtask/src/lint.rs` with fixture
  `tests/fixtures/semantics/canonical.rs`.
- Verification: `scripts/check-closeout.py --pre-push` passed 8/8 steps (1546/1546 tests, including
  `canonical semantics ok (202 files; fixture: 8/8 flagged)`).


