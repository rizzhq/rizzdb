# ADR-0095 — Native SQL arrays, ordered-set aggregates, and set-returning functions

- **Status:** accepted
- **Created:** 2026-12-20
- **Amends:** [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0057](0057-virtual-pg-catalog-and-information-schema-views.md), [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0069](0069-one-bound-aggregate-plan-for-grouped-selects.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)
- **Amended by:** [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md), [ADR-0127](0127-native-interval-and-time-types.md), [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)
- **Related:** [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)

## Context

ORM schema reflection (SQLAlchemy `get_pk_constraint`, `get_unique_constraints`, `get_indexes`,
`HasIndexTest`, `CompositeKeyReflectionTest`, `ArrayTest`) and standard PostgreSQL queries rely on:

1. Typed native SQL `ARRAY` columns (`INT[]`, `TEXT[][]`, `ARRAY(SELECT ...)` closing `DIFF-08`)
   carrying PostgreSQL array wire OIDs (`1000..1231`, `199`) with both text and v3 binary wire
   codecs,
2. Intra-aggregate ordering (`array_agg(expr ORDER BY ...)`, `string_agg(expr, delim ORDER BY ...)`)
   and boolean aggregates (`bool_and`/`every`, `bool_or`),
3. Set-returning functions (`unnest`, `generate_subscripts`, `generate_series`) in both the `SELECT`
   target list (PostgreSQL lockstep zip) and the `FROM` clause (`WITH ORDINALITY`).

Adding heap-allocated nested `DataType` enums would break `DataType: Copy` across the entire query
pipeline, storage engine, and columnar batch kernels.

## Decision

1. **Logical `DataType::Array(ArrayElemType)` over `PhysicalType::Text`:**
   - Represent SQL arrays as `DataType::Array(ArrayElemType)` where `ArrayElemType` is a flat
     `Copy` enum covering all scalar element types (`Bool`, `Int16`, `Int32`, `Int64`, `Float32`,
     `Float64`, `Decimal`, `Text`, `Bytes`, `Date`, `Timestamp`, `Json`).
   - Store canonical PostgreSQL array text literals (`{...}` or `[lb:ub]={...}` for non-1 lower
     bounds such as 0-based `pg_index.indkey` / `indclass`) in `PhysicalType::Text` (`Value::Text`),
     preserving `DataType: Copy` and avoiding invasive storage/LSM/index-key changes.
   - Persist `DataType::Array(elem)` in WAL/catalog schema codecs via data-type tag `12` followed by
     a 1-byte `ArrayElemType` discriminant.
   - Implement canonical multi-dimensional array parsing/formatting (up to 6 rectangular dimensions),
     subscripting, and PostgreSQL v3 binary array encode/decode (`ndim`, `has_null`, `elem_oid`,
     `dim`/`lbound` headers, element payloads) in `crates/rizzdb-core/src/array.rs`.

2. **Intra-aggregate `ORDER BY` and `ProjectSet` operator:**
   - Extend `SqlExpr::Agg`, `TypedExpr::Agg`, `PlanAgg`, and `AggState` with optional `order_by`
     clauses and `BoolAnd`, `BoolOr`, `ArrayAgg`, `ArrayAggDistinct`, `StringAgg`, and
     `StringAggDistinct` variants (all buffered states metered through `Reservation`).
   - Add a streaming `ProjectSet` operator (`crates/rizzdb-exec/src/project_set.rs`) that extracts
     target-list SRFs (`UNNEST`, `GENERATE_SUBSCRIPTS`, `GENERATE_SERIES`), evaluates them per
     input row under `Reservation` metering and cooperative cancellation, zips them in lockstep
     (padding shorter SRFs with `NULL`, emitting zero rows when all SRFs are empty), and composes
     with `FROM`, `JOIN`, `WHERE`, `GROUP BY`, `ORDER BY`, `DISTINCT`, and `LIMIT`/`OFFSET`.
   - Expose `pg_index.indkey` and `pg_index.indclass` as 0-based typed arrays (`[0:n-1]={...}`),
     `pg_constraint.conkey`/`confkey` and `pg_class.reloptions` as native arrays, keep
     `pg_index.indoption` as space-separated `int2vector` text matching psycopg/SQLAlchemy
     expectations, populate `pg_type` array rows (`_int4`, `_text`, etc.), and support 1-based
     column index lookup in `pg_get_indexdef(indexrelid, columnno, pretty)`.

## Consequences

- **Benefits:** `DataType` remains `Copy`, WAL remains backward-compatible (additive tag `12`),
  `DIFF-08` is closed, `pg_regress/arrays.sql` (48/0) matches live PostgreSQL 19.0 across both
  row and column layouts, all 12/12 SQLAlchemy ORM checks (including all 3 previously skipped
  reflection methods) pass with 0 skips, and `sqlalchemy-upstream` grows to 299/0 (`ArrayTest`,
  `HasIndexTest`, `CompositeKeyReflectionTest`).
- **Trade-offs:** Array columns are serialized canonically in text form internally (parsed on
  subscript/SRF/binary-wire operations) rather than a dedicated binary array column vector; this
  keeps storage simple and can be specialized later behind `DataType::Array` without changing SQL
  or wire contracts.

## Amendments

### 2026-12-22 — [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md)

Adds distinct `TypeKind::Array` with element-checked `DataType::admits` and lowers array `||` to `ARRAY_CAT`/`ARRAY_APPEND`/`ARRAY_PREPEND`.

### 2026-12-23 — [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)

Replaces stringified `Value::Text` array backing with binary `ArrayVal(Arc<[u8]>)`, `ColumnVec::Array`, and order-preserving array keys.

### 2026-12-30 — [ADR-0127](0127-native-interval-and-time-types.md)

Extends `ArrayElemType` with `Interval` (`_interval` OID 1187) and `Time` (`_time` OID 1183).

### 2026-12-30 — [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

Extends `ArrayElemType` with `Enum(EnumTypeId)` (`TAG_ENUM = 17`) for native `ENUM[]` arrays.
