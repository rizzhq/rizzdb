---
id: ISS-3h51
title: "Logical type integrity (Value::Uuid, CoercionContext, Decimal param WHERE) and planner cast/cross-width unwrapping"
status: done
priority: P0
milestone: MS-0042
depends: []
created: 2026-12-21
adrs: [ADR-0098]
closed: 2026-12-22
---

# ISS-3h51 — Logical type integrity (Value::Uuid, CoercionContext, Decimal param WHERE) and planner cast/cross-width unwrapping

## Goal

Addresses findings 6 (`SQL-uuid-array-unvalidated-text`), 11 (`LEAD-param-type-pk-scan`), and 14
(`SQL-timezone-ignored`) of the [2026-12-21 review](../reviews/2026-12-21-claude.md) together with
the sibling type-aliasing, `Decimal` parameter rounding, and planner full-scan fallback defects
found in our codebase audit:

1. **Logical type integrity & strict coercion boundaries (PG & DuckDB pattern):**
   - Introduce `Value::Uuid([u8; 16])` (inspired by `refs/postgres/src/backend/utils/adt/uuid.c`
     and `refs/duckdb/src/common/types/uuid.cpp`) and separate `TypeKind::{Text, Uuid, Array}` so
     `DataType::admits` validates actual UUID and array values/elements rather than accepting any
     `Value::Text`.
   - Adopt PG's 3-tier `CoercionContext { Implicit, Assignment, Explicit }`
     (`refs/postgres/src/backend/parser/parse_coerce.c:79-132, 3180-3315`) with untyped string
     literals distinct from `TEXT`, funneling ALL write/DDL paths (`INSERT`, `INSERT ... SELECT`,
     `UPDATE`, `ON CONFLICT DO UPDATE`, `DEFAULT`, `ALTER TABLE ADD COLUMN DEFAULT`, `COPY`,
     `bind_param_values`, and `TableDef::check_row`) through one assignment coercion/validation
     barrier.
   - Reject implicit cross-type `uuid = text`, `uuid LIKE ...`, `uuid::varchar(n)`, and fix
     `ARRAY || ARRAY` / `ARRAY || elem` (typed as array), `ARRAY_APPEND`/`ARRAY_PREPEND` element
     type checks, mixed incompatible `ARRAY[1, 'x']`, and `ARRAY[bytea]` empty-string corruption.
   - Fix silent `Decimal` parameter rounding in `WHERE` predicates (`bind_param_values` in
     `crates/rizzdb-exec/src/lib.rs:295-308`): follow PG `paramtypmod = -1`
     (`refs/postgres/src/backend/parser/parse_param.c:187-240`) and DataFusion `max(s1, s2)`
     widening (`refs/datafusion/datafusion/expr-common/src/type_coercion/binary.rs:1364-1535`) so
     `WHERE price = $1` with `10.555` never rounds to `10.56` or throws `NumericOverflow`.
2. **Honest UTC-only `SET timezone`:**
   Reject non-UTC `SET timezone` (and startup `options=-c timezone=...`) with `0A000` (matching
   other unsupported semantics-changing GUCs) and document UTC-only behavior; full IANA timezone
   support is tracked separately in `ISS-n7qq`.
3. **Planner cast/cross-width unwrapping across ALL access paths (DataFusion & DuckDB pattern):**
   Inspired by `refs/datafusion/datafusion/expr-common/src/casts.rs:28-161, 852-1021`,
   `refs/datafusion/datafusion/physical-expr/src/simplifier/unwrap_cast.rs`, and
   `refs/duckdb/src/optimizer/rule/comparison_simplification.cpp:84-192`:
   - Unwrap lossless `CAST($1 AS ...)` / `$1::type` / `'...'::type` and coerce cross-width
     `Int16`/`Int32`/`Int64`, `Decimal`, and `Date`/`Timestamp` values before access-path
     selection in `crates/rizzdb-exec/src/access.rs` and `LookupJoin` (`join.rs`), folding
     out-of-range equality to empty/false (`ConstantOrNull(col, false)`).
   - Coerce `TypedExpr::InSet` values in `TypeCoercer`, align `Prepared::explain` with
     `execute_all` param binding, clean up `EXPLAIN` `CAST` display formatting, and add `Float32`
     to `Float64` access-path guards.
4. **Planner Access-Path Invariant Oracle:**
   Add a permanent parametric test matrix over `(Lsm, Column) × column types × (literal, $1 same/
   cross-width, CAST($1), $1::type) × (=, IN, range, LookupJoin)` asserting BOTH fast `EXPLAIN`
   plans and exact result equivalence against an unindexed full scan (including out-of-range
   boundary values), plus driver-default `psycopg` point-lookup checks.

Reproducers: [`SQL-uuid-array-unvalidated-text.sql`](../reviews/2026-12-21-claude/SQL-uuid-array-unvalidated-text.sql),
[`LEAD-param-type-pk-scan.py`](../reviews/2026-12-21-claude/LEAD-param-type-pk-scan.py),
[`SQL-timezone-ignored.py`](../reviews/2026-12-21-claude/SQL-timezone-ignored.py).

When this closes: all three reproducers pass, `Decimal` `WHERE` parameters never silently round,
the type-agreement oracle validates non-literal `UUID`/`Array` expressions, and the Planner
Access-Path Invariant Oracle passes across row and column storage.

## Behavior

- **Native `Value::Uuid([u8; 16])` & strict `TypeKind` separation (`ADR-0098`):**
  - `Value::Uuid([u8; 16])` is stored as a 16-byte fixed-width `PhysicalType::I128` via an
    order-preserving bijection (`uuid_to_i128` / `i128_to_uuid`) and WAL/SSTable value tag `17`.
  - `TypeKind::{Text, Uuid, Array}` are distinct; `DataType::admits` enforces `Value::Uuid` for
    `Uuid` and validates PG array syntax & per-element values (`validate_pg_array`) for `Array(_)`.
  - `gen_random_uuid()` produces `Value::Uuid`; `ARRAY[bytea]` and array formatting use `pg_text()`
    so binary elements never collapse to empty strings.
- **3-tier `CoercionContext` & unified assignment barrier (`ADR-0098`):**
  - `DataType::can_coerce` / `can_cast_to` enforce PG's `Implicit` / `Assignment` / `Explicit`
    boundaries: `uuid = text`, `uuid LIKE ...`, `uuid::varchar(n)`/`char(n)`, `array = text`,
    mixed incompatible `ARRAY[1, 'x']`, `ARRAY_APPEND`/`ARRAY_CAT` mismatches, and implicit
    text-to-uuid / text-to-array writes fail with `42804` (`TypeMismatch`) or `22P02`.
  - `ARRAY || ARRAY`, `ARRAY || elem`, and `elem || ARRAY` lower to typed `ARRAY_CAT` /
    `ARRAY_APPEND` / `ARRAY_PREPEND` with element compatibility checking.
  - All write and DDL paths (`INSERT VALUES`, `INSERT ... SELECT`, `UPDATE`, `ON CONFLICT DO UPDATE`,
    `DEFAULT`, `ALTER TABLE ADD COLUMN DEFAULT`, `COPY`, `TableDef::check_row`) funnel through
    `Value::coerce_for_assignment` and strict untyped-literal rules.
- **Non-rounding `Decimal` `WHERE` parameters:**
  - `bind_param_values` (`DataType::admits_param` + `bind_param_value`) preserves a `Decimal`
    parameter's natural scale in query predicates instead of rounding to the target column's scale.
- **Honest UTC-only `TimeZone`:**
  - `SessionGucs::try_from_startup` (including `options=-c timezone=...` / `--timezone=...`) and
    `SET timezone` / `SET TIME ZONE` accept UTC aliases (`UTC`, `Etc/UTC`, `GMT`, `+00:00`, `LOCAL`,
    `DEFAULT`) and reject non-UTC time zones with `0A000` (`FATAL` at startup, `ERROR` in session).
- **Planner cast/cross-width unwrapping across all access paths (`ADR-0098`):**
  - `DataType::coerce_cmp_for_target` folds cross-width integer, `Decimal`, and `Date`/`Timestamp`
    literals/parameters (and lossless `CAST(col AS ...)` / `CAST($1 AS ...)`) into `Exact`,
    `AlwaysFalse` (`Empty` / zero-key lookup), or `AlwaysTrue` (clearing `bounds_exact` so residual
    filters still reject `NULL`s) across PK point lookups, `IN` lists (`PG_IN_LIST` & `InSet`),
    range scans, secondary indexes, zone maps, and `DriveLeft` keyed joins (`join.rs`, guarded to
    same-domain integers so `KeyTable::I64` never mixes `Date`/`Timestamp`).
  - `TypeCoercer` losslessly coerces `TypedExpr::InSet` values; `Prepared::explain` binds params
    through `bind_param_values`; `EXPLAIN` renders `CAST` targets via `CastTarget::display_sql`;
    `Float32` is added to all `Float64` access-path/join guards.

## Tests

- [`crates/rizzdb-query/tests/fast/sql/type_integrity_and_planner_oracle.rs`](../../crates/rizzdb-query/tests/fast/sql/type_integrity_and_planner_oracle.rs):
  - `sql_uuid_and_array_type_integrity_and_reopen` (row & column storage, all `SQL-uuid-array-unvalidated-text.sql` cases, `ARRAY ||`, `ARRAY[bytea]`, secondary UUID index + WAL reopen).
  - `decimal_where_param_never_silently_rounds` (row & column storage, `10.555` / `10.550` / high-scale params across `=`, `<`, `<=`, `>`, `>=` + `EXPLAIN`).
  - `float32_indexed_preserves_signed_zero_and_nan` (row & column storage parity vs unindexed scan).
  - `planner_access_path_invariant_oracle` (permanent matrix over row/column × 9 types × literal/param/cast/IN/range/`DriveLeft` join/`InSet`, including `NULL` rows and out-of-range `AlwaysTrue`/`AlwaysFalse` boundaries).
- [`crates/rizzdb-server/tests/suite/pgwire_extended.rs`](../../crates/rizzdb-server/tests/suite/pgwire_extended.rs):
  - `pgwire_utc_only_timezone_startup_and_set` (`SQL-timezone-ignored.py` cases over startup & session `SET`).
  - `pgwire_cross_width_param_pk_point_lookup_and_copy_validation` (`LEAD-param-type-pk-scan.py` `int2`/`int4`/`int8` OIDs + `COPY FROM STDIN` UUID/array validation).
- [`crates/rizzdb-server/tests/suite/sqlstate_doc_parity.rs`](../../crates/rizzdb-server/tests/suite/sqlstate_doc_parity.rs): live `0A000` assertion for non-UTC `SET TIME ZONE`.

## Outcome

All three review reproducers (`SQL-uuid-array-unvalidated-text.sql`, `LEAD-param-type-pk-scan.py`,
`SQL-timezone-ignored.py`) are fixed at the root cause under `ADR-0098`. Native 16-byte `Value::Uuid`,
strict 3-tier SQL coercion across all write/DDL/query paths, non-rounding `Decimal` predicate
parameters, honest UTC-only `TimeZone` rejection (`0A000`), and full planner cast/cross-width
unwrapping with the permanent Planner Access-Path Invariant Oracle are in place and verified across
row and column storage.

