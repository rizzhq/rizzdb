---
id: ISS-3h51
title: "Logical type integrity (Value::Uuid, CoercionContext, Decimal param WHERE) and planner cast/cross-width unwrapping"
status: planned
priority: P0
milestone: MS-0042
depends: []
created: 2026-12-21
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
