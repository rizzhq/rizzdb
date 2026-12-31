# ADR-0026 — Decimal, date and timestamp types, and one type-dispatch point

- **Status:** accepted
- **Created:** 2026-11-15
- **Amends:** [ADR-0009](0009-own-batch-type-arrow-later.md), [ADR-0010](0010-scalar-data-types.md)
- **Amended by:** [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0084](0084-type-and-value-agreement-oracle-in-testing.md), [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md), [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md), [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0127](0127-native-interval-and-time-types.md), [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md), [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)
- **Related:** [ADR-0021](0021-columnar-query-results.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)

## Context

[ADR-0010](0010-scalar-data-types.md) deferred decimal, date and timestamp types ("Added with the SQL frontend"). The
e-shop needs them now: prices and amounts are money, and
orders and carts carry times. This decision adds `Decimal(p, s)`, `Date` and `Timestamp` "through one
type-dispatch point (codec, column block, kernels, key encoding)".

Today each place that handles values matches on `Value` or `DataType` itself: the row codec
(`rizzdb-log/src/codec.rs`), the column block (`rizzdb-lsm/src/colblock.rs`, encodings and zone
maps), the projection segments and delta logs (`rizzdb-column`), `ColumnVec` and `Column`
(`rizzdb-core/src/batch.rs`), the kernels (`rizzdb-query`), the bitmap index's value codes, the
key encoding, and the schema rules. Adding a type by adding arms to every match is about eight
edits per type and eight places to get wrong.

## Decision

1. **Three logical types.**
   - `DataType::Decimal { precision: u8, scale: u8 }` with `1 ≤ precision ≤ 18` and
     `0 ≤ scale ≤ precision`. A value is `Decimal { units: i64, scale: u8 }` meaning
     `units × 10^-scale`, with `|units| ≤ 10^precision − 1`. A column admits only values of its
     own scale (no implicit rescaling: [ADR-0010](0010-scalar-data-types.md)'s "no implicit casts").
   - `DataType::Date`: days since 1970-01-01 in the proleptic Gregorian calendar, from
     0001-01-01 to 9999-12-31.
   - `DataType::Timestamp`: microseconds since 1970-01-01T00:00:00, without a time zone (by
     convention UTC), over the same calendar range.
   `Value` gains `Decimal(Decimal)`, `Date(Date)` and `Timestamp(TimestampMicros)`. They sort
   after the initial five variants in `Value`'s internal cross-type order; within one column, order is
   numeric (decimals of one scale by `units`, dates and timestamps by their integer).
2. **Physical types.** Every data type maps to one of five physical types:
   `PhysicalType::{I64, F64, Bool, Text, Json}`. `Int64`, `Decimal`, `Date` and `Timestamp` are
   `I64` (the integer above); the other scalar types map to themselves. Physical order equals
   logical order for every type (decision 1), so zone maps, key encoding ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)), sorting,
   grouping, MIN/MAX and filters work on the physical value.
3. **One dispatch point.** `rizzdb-core/src/types.rs` holds everything type-specific:
   `DataType::physical()`, `DataType::admits(&Value)` (type, scale, precision and range),
   `DataType::decimal(p, s)` (the checked constructor), `DataType::kind()` and `TypeKind` (a
   type without parameters), `Value::physical()` (a borrowed physical value),
   `Value::from_physical(DataType, …)`, the predicates `is_key_type`, `is_index_type`,
   `is_projectable`, `is_orderable`, the aggregate result types and finishers (`sum_type`,
   `avg_type`, `sum_finish(i128)` with the overflow bound, `avg_finish(i128, count)` with the
   `10^s` scaling), parsing and display. `value.rs` keeps only the definition: the `Value`
   enum, its order, `kind()` and `same_type()`. **`Value::data_type()` is removed**: a decimal
   value cannot know its column's precision; checks use `DataType::admits`, kind comparisons
   `Value::kind()`. Every other module dispatches on `PhysicalType` or calls these
   functions, never matching a logical variant itself. Outside `types.rs`, `value.rs` and the row codec's
   value and data-type tags, no non-test code (the bench, whose workloads define schemas as
   data, excepted) names a `Decimal`, `Date` or `Timestamp` variant of `Value`, `DataType` or
   `TypeKind`, in `Type::` or `Self::` form or through a glob import;
   `scripts/check-disallowed.sh` enforces it. `value.rs` is exempt rather than moved into
   `types.rs`: it is the definition, and moving it would change every import without changing
   where behaviour per type lives.
4. **Columns carry their logical type.** `Column` gains `data_type: DataType`; `ColumnVec`
   stays physical (`ColumnVec::Int64(Vec<i64>)` holds the integers of all four `I64` types).
   `Column::get` builds the logical `Value` through `Value::from_physical`.
5. **Aggregates.** `SUM(Decimal(p, s))` accumulates the units in `i128` and returns
   `Decimal(18, s)`, failing with `NumericOverflow` above 18 digits (as `SUM(Int64)` fails above
   `i64`). `AVG(Decimal(p, s))` returns `Float64`: the exact `i128` sum converted once, divided
   by `count × 10^s`. `MIN`/`MAX` keep the type. `SUM`/`AVG` of `Date` and `Timestamp` are
   rejected when the query is built. Comparisons need equal types (for decimals, equal scales).
6. **Where the types are accepted.** Table columns of every kind of table; primary keys
   ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)); bitmap indexes. Resident projections (`rizzdb-column`) **reject** columns of the
   three new types with `InvalidSchema`: they are to be retired (decision D4) and do
   not get the support.
7. **Encodings.** The row codec stays self-describing: value tags 6 (`Decimal`: scale `u8`,
   units `i64`), 7 (`Date`: days `i32`), 8 (`Timestamp`: micros `i64`); decoding rejects a value
   outside its type's range. A data type is encoded as its tag, followed for `Decimal` by
   precision and scale. Column blocks store the physical encoding of the physical type (FOR for
   `I64`).

## Alternatives considered

- **`i128` decimals (precision up to 38).** Twice the width
  for every value and a sixth physical type before wide decimals are needed. Revisit with the SQL frontend,
  where full `NUMERIC` precision is expected; widening is a new physical type behind the same
  dispatch point.
- **Arbitrary-precision decimals (PostgreSQL `numeric`).** Variable length, no FOR encoding,
  slow aggregates.
- **New `ColumnVec` variants per logical type.** That is the per-type dispatch this ADR
  removes; every kernel would gain arms that do the same integer work.
- **Time zones (`timestamptz`) and intervals.** Not needed for the workload; with SQL.
- **A date/time crate (`chrono`, `time`).** Civil-date conversion is about 40 lines (Hinnant's
  algorithm); no dependency for it.

## Consequences

- Adding a type that is physically an integer touches only `types.rs` and the codec tags.
- `Value::data_type()` goes; its eleven call sites use `DataType::admits` or
  `Value::kind()`.
- Query literals must be built at the column's scale (`Decimal::parse("12.50", 2)`); the SQL
  binder adds scale coercion and explicit casts.
- The column-primary scan and the kernels handle money and time at the cost of `Int64`.

## Amendments

### 2026-11-26

Changes from the initial decision:

- Decision 6 (resident projections reject the three types) is moot: projections are removed ([ADR-0035](0035-resident-projections-retired.md)).
- The predicate `is_projectable` no longer exists; `types.rs` gained `is_bandable`, `is_ordered_index_type` and others ([ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md) decision 3, [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md)).
- 2026-11-26 ([ADR-0035](0035-resident-projections-retired.md)): the crate `rizzdb-column` named in the context and in decision 6 is folded into `rizzdb-lsm`; the delta log is `rizzdb_lsm::memtable`.

### 2026-12-11

`types.rs` (keeping the single type-dispatch point of decision 3) now provides exact 128-bit
`Decimal` arithmetic (`+`, `-`, `*`, `/`, `%`, with division scale `max(s1, s2, 6)` clamped to
`18 - int_digits` and half-away-from-zero rounding), `ROUND`/`FLOOR`/`CEIL`, mixed numeric
coercion and comparison, `TimestampMicros::parse` with space separator and UTC `Z`/`+00:00`
suffixes, and `DATE_TRUNC` / `EXTRACT` / `DATE_PART` over `Date` and `Timestamp`.

### 2026-12-12

`DataType::Decimal { precision, scale }` now supports full 128-bit precision (`1 ≤ precision ≤ 38`,
`0 ≤ scale ≤ precision`), widening `Decimal::units` from `i64` to `i128` while preserving the single
type-dispatch point of decision 3 and zero overhead for narrow decimals:

- **Dual physical width:** `PhysicalType` and `Physical` gain `I128`, and `ColumnVec` gains
  `Int128(Vec<i128>)`. `DataType::Decimal { precision,. }.physical()` stays `PhysicalType::I64`
  for `precision ≤ 18` (`MAX_NARROW_DECIMAL_PRECISION`) so narrow decimals keep byte-identical WAL,
  FOR column blocks, and 8-byte keys, and maps `19 ≤ precision ≤ 38` to `PhysicalType::I128`
  (`Value::physical_for(t)` widens narrow-magnitude decimals to `Physical::I128` when writing into
  a wide column).
- **Additive encodings:** WAL/row codec keeps value tag `6` (`scale: u8` + `i64`) whenever `units`
  fits in `i64` and adds tag `10` (`scale: u8` + 16-byte LE `i128`) otherwise; LSM column blocks
  add `Encoding::Int128 = 12` (16-byte LE fixed-width) and `ZoneValue::Int128(i128)`; key encoding
  adds 16-byte big-endian `(units as u128) ^ (1 << 127)` (bitwise-inverted for `DESC`).
- **Errors & aggregates:** Invalid `(p, s)` specifications return `Error::InvalidParameterValue`
  (`SQLSTATE 22023`), and decimal overflow returns `Error::NumericOverflow` (`SQLSTATE 22003`).
  `SUM` over a narrow decimal column (`p ≤ 18`) keeps `Decimal(18, s)`; `SUM` over a wide decimal
  column (`p > 18`) returns `Decimal(38, s)`.

### 2026-12-12

Aligns `Decimal` division scale, SQL assignment rounding, and `AVG(Decimal)` with PostgreSQL 16
while keeping all type-specific dispatch inside `types.rs` (decision 3) and preserving the 38-digit
128-bit representation:

- **PostgreSQL `select_div_scale` division:** `Decimal::checked_div_mixed` and `AVG(Decimal)`
  select the quotient scale via PostgreSQL's base-10000 weight rule
  (`NUMERIC_MIN_SIG_DIGITS = 16`, `rscale = max(16 - 4 * qweight, s1, s2, 0)`), clamped to
  `38 - int_digits`, with exact 256-bit intermediate division and single-step half-away-from-zero
  rounding (e.g. `1.00 / 3` keeps 20 fractional digits instead of 6).
- **Half-away-from-zero assignment rounding:** SQL `INSERT`, `UPDATE`, `COPY FROM STDIN`,
  `DEFAULT`, and `CAST(.. AS NUMERIC(p, s))` round excess fractional digits half-away-from-zero
  (`1.005` → `1.01`, `-1.005` → `-1.01`) and fail with `Error::NumericOverflow` (`SQLSTATE 22003`)
  when the rounded integer part exceeds `precision - scale` digits. Predicate comparisons
  (`try_coerce_cmp_literal`, `parse_pg_text_param`) and `DataType::admits` remain strictly
  lossless and never round.
- **Exact `AVG(Decimal)`:** Decision 5's `Float64` conversion for `AVG(Decimal)` is replaced by
  exact `Decimal(38, s)` computed from the exact 128-bit/192-bit sum divided by `count` using
  `select_div_scale` (`AVG(Int64)` and `AVG(Float64)` continue returning `Float64`).

### 2026-12-15

Every value of a decimal `*` or `/` now has the scale its static type states, because aggregate
kernels, group keys and column vectors store decimal units at the type's scale; a value at another
scale was read 10^k off (`sum(price * qty)` returned 70970000 for 70.97) or reached a panic.

- **`*`:** typed at scale `s1 + s2` (capped at 38), which the exact product already carries —
  PostgreSQL's result.
- **`/`:** SQL division no longer picks the scale per value (`select_div_scale`). The quotient has
  `max(s1, s2, 16)` fractional digits (16 = `NUMERIC_MIN_SIG_DIGITS`), fewer only when its integer
  digits need the room; `DataType::arith_result` states the same scale. `1.00 / 3` returns
  `0.3333333333333333` (PostgreSQL: 20 digits) and `100000.00 / 3` returns
  `33333.3333333333333333` (PostgreSQL: 12). The user chose one fixed scale over per-value scales,
  which no fixed-scale column can hold; the difference from PostgreSQL is listed for the
  compatibility review.
- `AVG(Decimal)` keeps `select_div_scale`; it is computed by its accumulator, not a `/` value.

### 2026-12-15

The type and value agreement oracle ([ADR-0084](0084-type-and-value-agreement-oracle-in-testing.md)) found decimal expressions whose values carried a
scale other than the one their type states; they now follow one rule: every decimal value of an
expression has the scale of the expression's static type.

- **`AVG(Decimal(p, s))`** is typed `Decimal(38, avg_scale)` with `avg_scale = max(s, 16)` reduced
  to `38 - (p - s)`, the scale `/` gives `SUM / COUNT`; every path (column kernels, grouped and
  scalar accumulators) divides to it. It replaces `select_div_scale`, whose per-value scales no
  column can hold (an average was harmonized to the largest scale of its batch, so the type
  depended on the data). `AVG` over `NUMERIC(12, 2)` has 16 places; over `NUMERIC(38, 2)`, 2.
  PostgreSQL's per-value scale differs (`tests/pg_regress/numeric.sql` compares after `round`).
- **Bare `::numeric` / `CAST(x AS NUMERIC)`** keeps a decimal's type, gives an integer
  `Decimal(38, 0)`, and gives text, floats, JSON and parameters `Decimal(38, 16)`, rounding half
  away from zero (`'1.5'::numeric` is `1.5000000000000000`). It kept each value's natural scale
  under a `Decimal(38, 0)` description, so `SUM(t::numeric)` read units at the wrong scale and
  `GROUP BY t::numeric` panicked in debug builds. PostgreSQL keeps the natural scale; the
  difference is for the compatibility review.
- **Mixed-scale branches** of `CASE`, `COALESCE`, `GREATEST` and `LEAST` are cast to the common
  decimal type, as integer branches already were.
- **Quotients** have `max(s1, s2, 16)` places whatever the operands' precisions, and the
  evaluator divides to the scale `arith_result` states: `arith_result` narrowed the scale where
  the operands' integer digits might need the room, which for a quotient of `SUM`s (precision
  38) left the input scale (TPC-H Q14 `24.21` instead of `24.2057488653555219`), while values
  kept 16 places. A quotient whose integer part needs more than `38 - scale` digits (above
  10^22 at scale 16) now fails with `NumericOverflow` instead of dropping places.
- `AVG` keeps the narrowing, which is tight for it: an average has no more integer digits than
  its input, so it never overflows.

### 2026-12-20

Native narrow numeric types (`DataType::Int16`, `DataType::Int32`, `DataType::Float32`) are added
end-to-end across storage, physical vectors, codecs, keys, and SQL execution while keeping the
single type-dispatch point in `rizzdb-core/src/types.rs` (decision 3):

- **Physical types & vectors:** `PhysicalType` and `Physical` gain `I16`, `I32`, and `F32`;
  `ColumnVec` gains `Int16(Vec<i16>)`, `Int32(Vec<i32>)`, and `Float32(Vec<f32>)`; `Value` gains
  `Int16(i16)`, `Int32(i32)`, and `Float32(F32)`. `ColumnTypeBound::{SmallInt, Int}` is removed
  because declared widths (`SMALLINT`/`INT2`/`SMALLSERIAL`, `INT`/`INTEGER`/`INT4`/`SERIAL`,
  `BIGINT`/`INT8`/`BIGSERIAL`, `REAL`/`FLOAT4`) are now first-class `DataType` variants enforced
  everywhere.
- **Storage, WAL, keys, and column blocks:** The row codec adds value tags `14` (`Int16`, 2B LE),
  `15` (`Int32`, 4B LE), and `16` (`Float32`, 4B LE IEEE-754) and data-type tags `9`, `10`, and
  `11`. Primary-key and ordered-index key encoding writes big-endian sign-flipped 2-byte `i16`,
  4-byte `i32`, and 4-byte total-order `f32` keys. LSM column blocks add `Encoding::Float32 = 14`,
  `ZoneValue::{Int16, Int32, Float32}`, and admit `I16`/`I32` in `For`, `Dict`, `Rle`, and
  `Delta2` encodings.
- **Wire & catalog types:** `DataType::pg_oid` / `pg_type_name` emit PostgreSQL OIDs `21` (`int2`),
  `23` (`int4`), `20` (`int8`), `700` (`float4`), and `701` (`float8`) with matching 2-, 4-, and
  8-byte binary parameters and results in `pgwire`. Cross-width integer foreign keys
  (`SMALLINT REFERENCES BIGINT`, etc.) are supported with checked widening/narrowing (`22003` on
  `ON UPDATE CASCADE` overflow).

### 2026-12-20 — [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md)

Adds `DataType::Array(ArrayElemType)` (`Copy`, WAL type tag 12) and PostgreSQL v3 array wire codecs in `rizzdb-core`.

### 2026-12-20 — [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)

Adds `DataType::Uuid` (OID 2950) and `DataType::Timestamptz` (OID 1184) to `rizzdb-core`.

### 2026-12-22 — [ADR-0098](0098-native-uuid-values-3-tier-sql-coercion-and.md)

Moves `Value::Uuid([u8; 16])` onto `PhysicalType::I128` and centralizes `CoercionContext` and `is_lossless_order_preserving_cast` in `rizzdb-core::types`.

### 2026-12-22 — [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md)

Caps `Decimal` multiplication result scale at `s1.max(s2).max(16)` within 38 digits.

### 2026-12-23 — [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)

Adds binary `Value::Array(ArrayVal)` (WAL tag 19) and distinct `Value::Timestamptz(TimestampMicros)` (WAL tag 18) within `size_of::<Value>() == 24`.

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Enforces exhaustive wildcard-free `value_bytes` and `columns_bytes` estimators across all `Value` and `ColumnVec` variants via `xtask`.

### 2026-12-30 — [ADR-0127](0127-native-interval-and-time-types.md)

Adds `DataType::Interval` (OID 1186) and `DataType::Time` (OID 1083) while keeping `size_of::<Value>() == 24`.

### 2026-12-30 — [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)

Adds `#![no_std]` `TimeZone` in `rizzdb-core` and marks `Date`/`Timestamp` <-> `Timestamptz` casts non-order-preserving across DST zones.

### 2026-12-30 — [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

Adds `DataType::Enum(EnumTypeId)` and `Value::Enum(EnumVal)` (`PhysicalType::I64`) within `size_of::<Value>() == 24`.
