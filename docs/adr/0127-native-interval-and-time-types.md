# ADR-0127 — Native INTERVAL and TIME types

- **Status:** accepted
- **Created:** 2026-12-30
- **Amends:** [ADR-0009](0009-own-batch-type-arrow-later.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md), [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md), [ADR-0094](0094-sql-window-functions-and-aggregate-filter.md), [ADR-0095](0095-native-sql-arrays-ordered-set-aggregates-and-set.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)
- **Amended by:** [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)
- **Related:** [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)

## Context

PostgreSQL applications, analytics queries, and ORMs (SQLAlchemy `IntervalTest` / `Time*Test`,
Alembic migrations, `pgx`, `psycopg`) rely on native `INTERVAL` (OID `1186` / `_interval` `1187`)
and `TIME` without time zone (OID `1083` / `_time` `1183`) columns, literals, arithmetic, and
calendar/binning functions. Previously RizzDB only parsed ad-hoc interval strings inside window
`RANGE` bounds and had no native `INTERVAL` or `TIME` column types.

Constraints:
- `Value` MUST remain 24 bytes (16-byte payload + discriminant/alignment), and `DataType` MUST
  remain `Copy`.
- `rizzdb-core` builds under `#![no_std]`.
- WAL, LSM/columnar storage, and ordered indexes must remain backward-compatible with existing
  data files.
- PostgreSQL `INTERVAL` equality and ordering treat `1 month = 30 days = 720 hours` (`i128` span
  in microseconds), which is non-injective over stored `(months, days, micros)` components.

## Decision

1. **Core value & type representations (`rizzdb-core`):**
   - `TimeMicros(i64)` represents time-of-day without time zone in `0..=86_400_000_000` µs
     (`00:00:00` through `24:00:00` inclusive). `DataType::Time` maps to `PhysicalType::I64`,
     is a key/index/bandable/ordered-index type, and carries PG OID `1083` (`_time` = `1183`).
   - `Interval { micros: i64, days: i32, months: i32 }` (16 bytes, preserving 24-byte `Value`)
     stores exact calendar months, days, and microseconds. `PartialEq`/`Eq`/`PartialOrd`/`Ord`/
     `Hash` compare and hash by `span_micros() -> i128 = i128::from(micros) + (i128::from(months) * 30 + i128::from(days)) * 86_400_000_000`,
     matching PostgreSQL `interval_cmp_value`. Exact component equality is exposed via
     `Interval::exact_eq`.
   - `DataType::Interval` introduces `PhysicalType::Interval` (cannot share `PhysicalType::I128`
     losslessly because `span_micros` is non-injective), carries PG OID `1186` (`_interval` =
     `1187`), is orderable and an ordered-index type (`is_ordered_index_type() == true`), and is
     excluded from primary/bitmap key types (`is_key_type() == false`) so `IndexOnly`/extremes
     decoding never reconstructs lossy `(months, days, micros)` from a `span_micros` key.
2. **Durability, storage, and wire encodings:**
   - WAL `DataType` tags (`rizzdb-log`): `15 = Interval`, `16 = Time`.
   - WAL `Value` tags (`rizzdb-log`): `21 = Time(i64 LE)`, `22 = Interval(micros: i64 LE, days: i32 LE, months: i32 LE)` (tag `20` is `TAG_BLOB_ARRAY`).
   - `ArrayElemType` tags (`rizzdb-core`): `15 = Interval`, `16 = Time` (stored inline as 16-byte
     and 8-byte little-endian elements inside `ArrayVal`).
   - Columnar chunk encoding (`rizzdb-lsm`): `Encoding::Interval = 15` (`q × 16` bytes:
     `micros LE | days LE | months LE`), using `ZoneValue::Int128(span_micros)` for zone-map
     min/max pruning. `DataType::Time` reuses `PhysicalType::I64` (`FOR`/`Delta2`/`Rle`/`Dict`
     and `ZoneValue::Int`).
   - Ordered index key encoding (`rizzdb-core`): `Interval` encodes `span_micros: i128` as
     sign-flipped 16-byte big-endian (matching `interval_cmp_value` for lookups, range scans, and
     `UNIQUE` enforcement); `decode_index_component` returns `None` for `PhysicalType::Interval`.
   - PostgreSQL v3 binary wire format: `TIME` is 8-byte big-endian `i64` µs; `INTERVAL` is
     16-byte big-endian `i64 time | i32 day | i32 month`. Text format matches PostgreSQL
     `IntervalStyle = postgres`.
3. **Arithmetic & built-in semantics:**
   - `date ± interval` promotes `date` to midnight `Timestamp` and returns `Timestamp`;
     `timestamp ± interval` / `timestamptz ± interval` add calendar months (clamping day to
     end-of-month), days, and microseconds; `timestamp - timestamp` / `timestamptz - timestamptz`
     apply `justify_hours` (`24h -> 1 day`); `time ± interval` disregards months/days and wraps
     modulo 24 hours; `time - time` returns `Interval`; `date + time` returns `Timestamp`;
     `interval * numeric` and `interval / numeric` cascade fractional months (`30 days`) and days
     (`86400 s`) down without cascading up.
   - `date_bin(stride, source, origin)` rejects `stride.months != 0` with `0A000`
     (`FeatureNotSupported`), rejects `stride <= 0` with `22008`, and floors toward `-infinity`.

## Alternatives considered

- **Map `Interval` onto `PhysicalType::I128`:** rejected because `span_micros` loses the
  distinction between `'1 month'` and `'30 days'` (and `'1 day'` vs `'24 hours'`), which breaks
  calendar arithmetic (`'2024-01-31'::date + interval '1 month'`), `EXTRACT`, and display.
- **Pack `Interval` into variable-length bytes (`PhysicalType::Bytes`):** rejected because
  fixed-width 16-byte storage avoids heap allocations in `Value`, `ColumnVec`, and `Encoding`.

## Consequences

- `Value` stays 24 bytes and zero-allocation for both `Interval` and `Time`.
- `DataType::Time` gains full PK, bitmap, banded, ordered, columnar, and index-only support with
  minimal code via `PhysicalType::I64`.
- `DataType::Interval` preserves exact PostgreSQL calendar fields while guaranteeing identical
  comparison, hashing, uniqueness, and zone-map pruning (`1 month = 30 days = 720 hours`).
- Revisit `timestamptz ± interval` DST wall-clock day/month addition once IANA
  session `TimeZone` is available in `Resources`.

## Amendments

### 2026-12-30 — [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)

Upgrades `timestamptz ± interval` month/day addition from UTC arithmetic to DST-aware wall-clock arithmetic in the session `TimeZone`.

### 2026-12-31

Upgrades ordered-index entries containing `INTERVAL` or `INTERVAL[]` columns (`Key::encode_index` /
`Key::decode_index`) from decode-failing sort-only keys to lossless, canonical keys compatible with
`.run` format 4:

- `Key::encode_index_prefix` remains pure 16-byte sign-flipped `span_micros` big-endian per
  non-NULL `Interval` (with `DESC` bitwise inversion), preserving PostgreSQL `interval_cmp_value`
  ordering on composite `(iv, b)` keys, `[prefix, prefix.succ())` range scans, and `UNIQUE`
  equivalence (`'1 mon' = '30 days' = '720:00:00'`).
- `Key::encode_index` appends an unflipped 8-byte `(months: i32 BE, days: i32 BE)` lossless trailer
  for each non-NULL `Interval` or `Interval[]` element **after** all sort-key columns and
  **before** the trailing 8-byte `row.sequence.to_be_bytes()` suffix (0 extra bytes for indexes
  without `Interval`, preserving `RunWriter`'s 8-byte trailing `RowId` invariant).
- `Key::decode_index` reconstructs `micros = span_micros - (months * 30 + days) * 86_400_000_000`
  algebraically and canonically (`Interval::from_span_and_months_days`), so Index-Only Scans,
  `MIN`/`MAX`, and `VERIFY` return exact `(months, days, micros)` values; `Key::decode_index_prefix`
  decodes bare span prefixes canonically across `[MIN_SPAN, MAX_SPAN]`
  (`Interval::from_span_micros_canonical`).
- Unique-index probes on lossless-trailer indexes use bounded forward range seeks over
  `[prefix, prefix.succ())` via `Key::index_sort_prefix`, and backfill validation / cross-structure
  `VERIFY` compare sort-key prefixes rather than slicing `len - 8`.

