# ADR-0098 — Native UUID Values, 3-Tier SQL Coercion, and Lossless Planner Unwrapping

- **Status:** accepted
- **Created:** 2026-12-22
- **Amends:** [ADR-0010](0010-scalar-data-types.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md), [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)
- **Amended by:** [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)
- **Related:** [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)

## Context

`DataType::Uuid` and `DataType::Array(_)` previously reused `Value::Text` and `TypeKind::Text` without type-level validation on write, allowing arbitrary text expressions (`INSERT ... SELECT text_col`, `'x' || 'y'`, `UPDATE ... SET alt = note::text`) to bypass UUID canonicalization and array validation, corrupting primary/unique keys and breaking array functions. Separately, bound `Decimal` parameters were rounded through `CastRegistry::cast_scalar` before `WHERE` evaluation, `CAST($1 AS T)` and cross-width integer parameters bypassed primary-key/index pushdowns (`LEAD` full-table scans), and `SET timezone` silently accepted non-UTC time zones while continuing to operate in UTC.

## Decision

1. **Native `Value::Uuid([u8; 16])` backed by `PhysicalType::I128`:** `Value::Uuid` stores canonical 16-byte big-endian UUIDs with distinct `TypeKind::Uuid` and WAL/row codec tag `17`. Storage maps `[u8; 16]` ↔ `i128` via an order-preserving bijection (`uuid_to_i128(b) = (u128::from_be_bytes(b) ^ (1 << 127)) as i128`), reusing `ColumnVec::Int128`, `colblock` zone maps, and `Key` big-endian encodings (whose sign-bit flip writes the literal 16 UUID bytes). `DataType::Array(elem)` keeps canonical PG array text on `PhysicalType::Text` with distinct `TypeKind::Array` and element-validated `DataType::admits`.
2. **PostgreSQL 3-tier coercion (`CoercionContext::{Implicit, Assignment, Explicit}`) in `rizzdb-core::types` ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)):** Untyped string literals (`unknown`) parse at bind time; typed `TEXT` expressions never implicitly or assignment-coerce to `UUID`, `ARRAY`, numeric, or temporal columns (rejected with `Error::TypeMismatch`, SQLSTATE `42804`). `uuid::varchar(n)`/`char(n)`, `uuid = text`, `uuid LIKE ...`, and incompatible `ARRAY[...]`/`ARRAY || ...` operands fail at bind time; `||` with any array operand lowers to `ARRAY_CAT`/`ARRAY_APPEND`/`ARRAY_PREPEND`.
3. **Lossless `Decimal` parameters & planner cast/cross-width unwrapping:** `DataType::bind_param_value` preserves exact natural scale on `Decimal` parameters (no rounding in `WHERE`; DML assignment funnels still round/range-check). `access.rs` and `join.rs` unwrap lossless order-preserving casts (`DataType::is_lossless_order_preserving_cast`), evaluate constant/parameter expressions (`CAST($1 AS T)`), and rewrite cross-width/mixed-scale comparisons via `DataType::coerce_cmp_for_target` (folding out-of-range/fractional equalities to `Read::Nothing`, tightening bounds, and guarding `Float32` alongside `Float64`).
4. **Honest UTC-only `TimeZone`:** `SET TIME ZONE` and startup `TimeZone` / `options=-c timezone=...` accept UTC aliases only and reject non-UTC zones with `Error::Unsupported` (SQLSTATE `0A000`) until full IANA timezone support is added.

## Alternatives considered

- **Keep `Value::Text` for UUIDs and add validation hooks at each DML site:** brittle; every new write, index, decode, or expression path could reintroduce unvalidated text, and 36-byte UTF-8 keys waste >2× storage and key space.
- **Dedicated `PhysicalType::Uuid` columnar encoding:** duplicates `ColumnVec::Int128`, `ZoneValue::Int128`, `memtable`, and `key.rs` machinery with zero storage or semantic advantage over the order-preserving `i128` bijection.

## Consequences

- UUID columns, indexes, zone maps, and wire codecs are type-safe and 16-byte compact; malformed text can never enter UUID or array columns through any SQL or storage path.
- Existing databases with pre-`ADR-0098` text-encoded UUID rows require format migration (not a concern pre-v1; WAL codec tag `17` is backward-compatible for tables without UUIDs).
- Prepared queries with explicit casts or cross-width integer parameters (`int2`/`int4`/`int8`) consistently hit primary-key, secondary-index, zone-map, and `LookupJoin` paths across LSM and Column engines.
- Revisit UTC-only `TimeZone` rejection when IANA timezone support is implemented ([ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)).

## Amendments

### 2026-12-30 — [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)

Replaces UTC-only `SET TIME ZONE` (`0A000` rejection) with full embedded IANA TZif and POSIX TZ support.
