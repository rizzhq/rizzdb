---
id: ISS-0n52
title: "Support full 128-bit DECIMAL(p, s) precision up to 38 digits"
status: done
priority: P1
milestone: MS-0026
depends: [ISS-6y3w]
created: 2026-12-11
adrs: [ADR-0026]
closed: 2026-12-12
---

# ISS-0n52 — Support full 128-bit DECIMAL(p, s) precision up to 38 digits

## Goal

Live PostgreSQL 16 differential testing showed that `DECIMAL(p, s)` / `NUMERIC(p, s)` rejects
precisions above 18 even though `README.md` and `docs/postgresql-compatibility.md` advertise
exact 128-bit `DECIMAL`/`NUMERIC` arithmetic:

- `SELECT 12345678901234567890.12345::numeric(25,5) + 0.87655::numeric(25,5)` fails with:
  `XX000: invalid schema: Decimal(25, 5): needs 1 ≤ p ≤ 18 and s ≤ p` (PostgreSQL 16 returns
  `12345678901234567891.00000`).

*(Note: exact fixed-point parsing and comparison of untyped decimal literals such as
`SELECT 0.1 + 0.2 = 0.3` and `WHERE c >= 1.50` is tracked separately as P0 in `ISS-6y3w`.)*

When this issue closes:

- `DECIMAL(p, s)` / `NUMERIC(p, s)` supports full 128-bit decimal precision (`1 <= p <= 38`,
  `0 <= s <= p`) across schema validation, row and column storage codecs, WAL/catalog encoding,
  ordered/bitmap index keys, expressions, aggregates, and `pgwire` text/binary formatting.
- Out-of-range `(p, s)` specifications return `SQLSTATE 22023` (`invalid_parameter_value`) rather
  than `XX000`, and arithmetic overflow beyond 128-bit bounds returns `SQLSTATE 22003`
  (`numeric_value_out_of_range`).
- Unit, storage round-trip (`row` and `column`), and PostgreSQL 16 differential tests cover
  high-precision (`p > 18` up to `38`) literals, casts, arithmetic, aggregates, and index scans.

## Behavior

- **Full 128-bit `Decimal` value & dual physical width (`ADR-0026` amendment, `crates/rizzdb-core`):**
  - Widen `Decimal::units` from `i64` to `i128`, raising `MAX_DECIMAL_PRECISION` from `18` to
    `38` (with `MAX_NARROW_DECIMAL_PRECISION = 18` and `POW10: [i128; 39]` up to `10^38`).
  - Add `PhysicalType::I128`, `Physical::I128(i128)`, and `ColumnVec::Int128(Vec<i128>)`.
  - Keep `DataType::Decimal { precision, scale }` with `precision <= 18` on `PhysicalType::I64`
    (preserving 100% byte-identical WAL, column blocks, FOR encoding, and zero overhead for
    existing narrow decimals), and map `19 <= precision <= 38` to `PhysicalType::I128`.
  - Add `Value::physical_for(&self, t: DataType) -> Physical<'_>` so typed columns with
    `PhysicalType::I128` always receive `Physical::I128(i128)` even for small-magnitude values
    whose unguided `Value::physical()` returns `Physical::I64`.
  - Update `Decimal` parsing, formatting, rounding, coercion, division/remainder/multiplication/
    addition/subtraction, and aggregates (`SUM`/`AVG`/`MIN`/`MAX`) in `types.rs` to operate up
    to 38 digits, returning `Error::NumericOverflow` on overflow beyond 38 digits / `i128` bounds.
  - Add `Error::InvalidParameterValue { message: String }` (`SQLSTATE 22023`) for out-of-range
    `DECIMAL(p, s)` parameters (`p == 0`, `p > 38`, `s > p`, negative precision/scale), and map
    `Error::NumericOverflow` to `SQLSTATE 22003` in `crates/rizzdb-server/src/wire.rs`.
- **Key encoding, WAL, and LSM column storage (`crates/rizzdb-core`, `crates/rizzdb-log`, `crates/rizzdb-lsm`):**
  - `key.rs`: encode `Physical::I128(n)` as order-preserving 16-byte big-endian
    `(u128::from_ne_bytes(n.to_ne_bytes()) ^ SIGN128).to_be_bytes()`, invertible for `DESC`
    ordered indexes and primary keys.
  - `codec.rs`: keep value tag `6` (`scale: u8` + `i64`) byte-identical whenever `units` fits in
    `i64`, and add additive value tag `10` (`scale: u8` + 16-byte LE `i128`) for wider values.
  - `rizzdb-lsm`: add `Encoding::Int128 = 12` (16-byte LE fixed-width blocks), `ZoneValue::Int128(i128)`
    zone maps, and an `i128` arena in `memtable::log` / `memtable::view` for column-primary tables.
- **Query execution & indexes (`crates/rizzdb-query`, `crates/rizzdb-index`):**
  - Support `ColumnVec::Int128` across filter/sort/join/aggregate/expression kernels and ordered
    indexes so `DECIMAL(p, s)` with `19 <= p <= 38` works identically across `row` and `column`
    tables, primary keys, unique/ordered indexes, aggregates, and `pgwire`.

## Tests

- `crates/rizzdb-core/src/types.rs` & `key.rs` & `batch.rs`: unit/proptest coverage for 19..=38
  digit `Decimal` construction, parsing, arithmetic, overflow (`NumericOverflow`), out-of-range
  `(p, s)` (`InvalidParameterValue`), `ColumnVec::Int128`, and order-preserving 16-byte key
  encoding (ASC & DESC).
- `crates/rizzdb-log/src/codec.rs`: round-trip tests for narrow (tag 6) and wide (tag 10)
  `Decimal` values and `DataType::Decimal { precision: 38, scale: 10 }`.
- `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`:
  - `wide_decimal_128bit_precision_across_storage_indexes_aggregates_and_reopen`: tests
    `DECIMAL(25, 5)` and `DECIMAL(38, 10)` across `row` and `column` tables, primary keys,
    ordered/unique indexes, casts, arithmetic (`12345678901234567890.12345::numeric(25,5) +
    0.87655::numeric(25,5) = 12345678901234567891.00000`), `SUM`/`AVG`/`MIN`/`MAX`, `ORDER BY`,
    overflow (`NumericOverflow`), out-of-range `(p, s)` (`InvalidParameterValue`), checkpoint,
    and reopen.
- `crates/rizzdb-server/tests/suite/pgwire_basic.rs`:
  - Verify `SQLSTATE 22023` on `DECIMAL(0, 0)` / `DECIMAL(39, 0)` / `DECIMAL(5, 6)`, `SQLSTATE
    22003` on decimal overflow, and exact 25/38-digit results over `pgwire`.

## Outcome

- Implemented full 128-bit `DECIMAL(p, s)` / `NUMERIC(p, s)` support (`1 ≤ p ≤ 38`, `0 ≤ s ≤ p`)
  end-to-end across core types (`rizzdb-core`), SQL lexer/parser (`rizzdb-sql`), WAL/row codec
  (`rizzdb-log`), LSM column blocks/zone maps/memtable arenas (`rizzdb-lsm`), transaction & index
  layers (`rizzdb-txn`, `rizzdb-index`), query execution & aggregates (`rizzdb-query`), and
  `pgwire` (`rizzdb-server`), documented in `ADR-0026` (amendment `2026-12-12, ISS-0n52`).
- Preserved zero overhead for narrow decimals (`p ≤ 18` stays on `PhysicalType::I64`, tag `6`,
  and FOR column encoding) and stored `Decimal::units` as `[u8; 16]` (1-byte aligned, 17 bytes)
  so `size_of::<Value>()` remains 24 bytes (verified by unit test).
- Added exact 256-bit intermediate decimal arithmetic (`checked_{add,sub,mul,div,rem}_mixed`),
  exact 192-bit signed `Sums` aggregation for order-independent `SUM` and single-rounding `AVG`,
  PostgreSQL >64-bit integer literal promotion to `Decimal(scale = 0)`, `Error::InvalidParameterValue`
  (`SQLSTATE 22023`), and `Error::NumericOverflow` (`SQLSTATE 22003`).
- Independent durability/codec review identified and resolved 6 findings before closeout:
  `I128` hash & `slot_is` normalization for small values in wide columns, `Decimal::round`
  saturating drop, exact 192-bit `Sums` accumulator, mixed-scale `DataType::common_type`
  widening, panic-free `ValueChunk::decode_range` on invalid types, and `DeltaRoot::heap_bytes`
  accounting for the `i128s` arena.
- Verified with `scripts/check-closeout.py --fast` (1,444 / 1,444 CI nextest tests passing,
  `xtask check-disallowed`, clippy, rustdoc, doctests, `--no-default-features`).


