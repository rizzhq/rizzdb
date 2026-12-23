---
id: ISS-qma1
title: "Native binary Array(T) and distinct Timestamptz with order-preserving keys"
status: done
priority: P1
milestone: MS-0045
created: 2026-12-23
adrs: [ADR-0104]
closed: 2026-12-23
---

# ISS-qma1 — Native binary Array(T) and distinct Timestamptz with order-preserving keys

## Goal

Replace the stringified `Value::Text("{...}")` representation for `DataType::Array(T)` and the
overloaded `Value::Timestamp` representation for `TIMESTAMPTZ` with native, type-safe values and
exact PostgreSQL ordering semantics, grounded in `refs/postgres/src/include/utils/array.h`,
`refs/postgres/src/backend/utils/adt/arrayfuncs.c`, and `refs/arrow-rs/arrow-row/src/list.rs`:

1. **Native binary `ArrayVal(Arc<[u8]>)`**: add `Value::Array(ArrayVal)`, `ColumnVec::Array`, and
   `BlobKind::Array` (keeping `size_of::<Value>() == 24` and zero-copy out-of-row `.blb` storage),
   paired with a dedicated prefix-free `key.rs` encoder (`0x01` non-null elem, `0x02` null elem,
   `0x00` end-of-elements, followed by `(ndim, dims, lbounds)` tie-breaker *after* `0x00`,
   invertible via `!b` for `DESC`).
2. **Exact PG array semantics**: inner `NULL` sorts **LAST** (`NULL > non-NULL`), mixed-scale
   `NUMERIC[]` uses `Decimal::cmp_mixed` / `Decimal::canonical_key()` (`{1.0} = {1.00}`), exclude
   `Array(Json)` from `is_orderable()`, and hard-split `int2vector`/`oidvector` whitespace parsing
   (OID 22/30 only, 0-based, 1D, no NULLs) out of `parse_pg_array`.
3. **Distinct `Value::Timestamptz(TimestampMicros)`**: keep `PhysicalType::I64` (zero changes to
   `ColumnVec`/`colblock.rs`/`key.rs`), fixing all `&Value` formatter leaks; preserve cross-temporal
   `sql_set_eq`/`sql_set_hash` and add a dedicated WAL codec tag.
4. **ADR**: document the binary `ArrayVal` / `key.rs` encoding and `Value::Timestamptz` contract.

## Done when

- `size_of::<Value>() == 24` holds, `DataType::Array(T)` values round-trip as `Value::Array` across
  LSM, Column, WAL, out-of-row `.blb`, ordered indexes, and `pgwire` text/binary codecs.
- `Value::Timestamptz` formats with timezone offset unambiguously from `&Value` without leaking
  `TIMESTAMP` formatting, and cross-temporal comparisons/hashes match PG.
- Unit, property, and PG19 `pgwire` tests cover inner NULL ordering, mixed-scale `NUMERIC[]`,
  `DESC` index scans, `Array(Json)` rejection in `ORDER BY`/`USING ORDERED`, and `int2vector`.

## Outcome

- Added `ArrayVal(Arc<[u8]>)` (`crates/rizzdb-core/src/array_val.rs`), `Value::Array(ArrayVal)`,
  `ColumnVec::Array`, `PhysicalType::Array`, and `BlobKind::Array` (`size_of::<ArrayVal>() == 16`,
  `size_of::<Value>() == 24`), documented in `ADR-0104`.
- Implemented prefix-free order-preserving array key encoding (`encode_array_key` /
  `decode_array_key_xor`) with PG inner-NULLs-last ordering, mixed-scale `NUMERIC[]` canonicalization,
  `(ndim, dims, lbounds)` tie-breaking after `0x00`, and bitwise inversion for `DESC` indexes.
- Excluded `DataType::Array(ArrayElemType::Json)` from `is_orderable()` / `is_ordered_index_type()`,
  and split `int2vector` (OID 22) / `oidvector` (OID 30) whitespace parsing out of `parse_pg_array`.
- Added distinct `Value::Timestamptz(TimestampMicros)` (keeping `PhysicalType::I64`) with dedicated
  WAL tag `18`, unambiguous `+00` formatting from `&Value`, and cross-temporal `sql_set_eq`/`sql_set_hash`.
- Wired native `Value::Array` and `Value::Timestamptz` end-to-end across `rizzdb-core`, `rizzdb-log`,
  `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-exec` (all array functions, `ARRAY_AGG`, `UNNEST`,
  `GENERATE_SUBSCRIPTS`, `ANY`/`ALL`, `ArraySubquery`), `rizzdb-query` (`pg_catalog`, `catalog_funcs`),
  and `rizzdb-server`.
- Verified with unit tests (`array_val::tests`), end-to-end SQL/ordered-index/WAL reopen tests
  (`native_array_ordered_index_asc_desc_mixed_scale_and_timestamptz`), and `scripts/check-closeout.py --pre-push`.
