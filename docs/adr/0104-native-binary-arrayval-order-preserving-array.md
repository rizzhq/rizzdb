# ADR-0104 — Native binary ArrayVal, order-preserving array keys, and distinct Value::Timestamptz

- **Status:** accepted
- **Created:** 2026-12-23
- **Amends:** [ADR-0009](0009-own-batch-type-arrow-later.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)
- **Amended by:** [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0127](0127-native-interval-and-time-types.md), [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)
- **Related:** [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md), [ADR-0126](0126-compact-32-byte-error-layout-enum-generated.md)

## Context

Previously, `DataType::Array(T)` values were stored as stringified `Value::Text("{...}")` and
`DataType::Timestamptz` values shared `Value::Timestamp(TimestampMicros)`:
- Comparing or indexing `Array(T)` sorted by raw ASCII text (`"{10}" < "{2}"`, `"{NULL}" < "{a}"`)
  rather than PostgreSQL element-wise semantics, and `parse_pg_array` fell back to whitespace
  splitting for all array types rather than restricting it to `int2vector`/`oidvector`.
- Any `&Value` formatting path (`format_text`, `pg_text`, `to_sql_literal`, `Display`) lost the
  distinction between `TIMESTAMP` and `TIMESTAMPTZ`, forcing callers to special-case `DataType`.

## Decision

1. **Compact binary `ArrayVal(Arc<[u8]>)` (`Value::Array`, `ColumnVec::Array`, `BlobKind::Array`):**
   - `Value::Array(ArrayVal)` keeps `size_of::<Value>() == 24` (`ArrayVal` wraps `Arc<[u8]>`).
   - Binary layout (modeled on PostgreSQL `ArrayType`):
     `[elem_tag: u8, ndim: u8, flags: u8 (bit 0 = has_nulls), reserved: u8 = 0]` followed by
     `ndim` LE `u32` dims, `ndim` LE `i32` lower bounds, optional `ceil(nitems / 8)` LSB-first
     non-null validity bitmap (when `flags & 1 != 0`), and row-major non-null element payloads
     (fixed-width LE scalars; `1 + 16` byte `(scale, i128)` for `Decimal`; `u32 len + bytes` for
     `Text`/`Json`/`Bytes`).
   - Out-of-row `.blb` storage uses `BlobKind::Array = 4` (`TAG_BLOB_ARRAY = 20`) with zero-copy
     `ArrayVal::as_bytes()`; inline WAL/row codec uses tag `19`.
2. **Exact PostgreSQL array comparison, equality, hashing, and order-preserving `key.rs` encoding:**
   - Matches PostgreSQL `array_cmp`: row-major
     element-wise comparison with inner `NULL` sorting **LAST** (`NULL > non-NULL`), mixed-scale
     `NUMERIC[]` using `Decimal::cmp_mixed` / `Decimal::canonical_key()` (`{1.0} = {1.00}`), then
     `nitems`, `ndim`, `dims[i]`, `lbounds[i]`.
   - `key.rs` encodes `DataType::Array(T)` (`T != Json`) prefix-freely: per element `0x01` +
     self-delimiting order-preserving element bytes (non-null) or
     `0x02` (null), `0x00` end-of-elements, followed by `ndim: u8`, BE `dims`, and sign-flipped BE
     `lbounds`, inverted via `!b` for `DESC`.
   - `DataType::Array(ArrayElemType::Json)` is excluded from `is_orderable()` and
     `is_ordered_index_type()`.
   - `parse_pg_array` strictly requires `{...}` syntax; whitespace-separated `int2vector` (OID 22)
     and `oidvector` (OID 30) parsing is isolated to dedicated 1D 0-based non-NULL parsers.
3. **Distinct `Value::Timestamptz(TimestampMicros)`:**
   - Keeps `PhysicalType::I64` (zero changes to `ColumnVec`, `colblock.rs`, or `key.rs`) while
     eliminating `&Value` formatter leaks (`format_pg_tz()`).
   - Preserves cross-temporal `Date` / `Timestamp` / `Timestamptz` comparison and hashing
     (`sql_set_eq`, `sql_set_hash`, `sql_cmp_mixed`) and uses WAL/row codec tag `18`.

## Alternatives considered

- **Storing `Vec<Option<Value>>` inside `Value::Array`:** Rejected; bloats heap per element,
  prevents zero-copy `.blb` storage, and breaks flat binary cache/spill estimates.
- **Encoding array keys directly inside `ArrayVal`:** Rejected; order-preserving keys (NUL-escaped
  strings, canonicalized decimal exponents) are larger and lose `NUMERIC` display scale.

## Consequences

- Ordered indexes, `ORDER BY`, `GROUP BY`, `DISTINCT`, joins, and `pgwire` text/binary codecs share
  one typed binary representation with exact PostgreSQL semantics.
- Existing `Value::Timestamp` and `Value::Text` match sites must handle `Value::Timestamptz` and
  `Value::Array`; exhaustive matches enforce completeness at compile time.

## Amendments

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Covers `ColumnVec::Array` in exhaustive `columns_bytes` estimators and enforces metered `ArrayVal` decoding in `xtask`.

### 2026-12-30 — [ADR-0127](0127-native-interval-and-time-types.md)

Extends binary `ArrayVal` payloads and array key encoding with fixed-width 16-byte `Interval` and 8-byte `Time` elements.

### 2026-12-30 — [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

Extends `ArrayVal` binary headers with a 4-byte `EnumTypeId` prefix for `TAG_ENUM = 17` and stores elements as 8-byte `sort_order: i64`.
