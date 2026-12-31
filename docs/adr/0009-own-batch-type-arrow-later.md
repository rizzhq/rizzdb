# ADR-0009 — Own lightweight batch type; Arrow interchange later

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0021](0021-columnar-query-results.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md), [ADR-0127](0127-native-interval-and-time-types.md)
- **Related:** [ADR-0010](0010-scalar-data-types.md)

## Context

Operators and representations exchange data in batches. Apache Arrow is the obvious
interchange format and third-party query frameworks are worth evaluating, but both are large dependencies with
their own memory model, whereas the initial engine needs only a handful of operators.

## Decision

- `rizzdb-core` defines `Batch { row_ids: Vec<RowId>, columns: Vec<ColumnVec> }`, where
  `ColumnVec` is an enum of typed vectors (`Int64(Vec<i64>)`, `Float64`, `Bool`, `Text`,
  `Json`) with a separate validity bitmap.
- Every batch carries `row_ids` so that recheck ([ADR-0008](0008-bitmap-index-candidate-superset.md)) and delta merge ([ADR-0007](0007-column-segments-with-delta-merge.md)) work on
  any batch.
- Batches are immutable once produced. Selection vectors are used for filtering instead of
  copying.
- No Arrow or external query-engine dependency initially. Evaluating Arrow interchange is a later item with an explicit
  question: can they be adopted without constraining the storage model?

## Alternatives considered

- **Arrow `RecordBatch` from the start:** good ecosystem fit, but heavier compile times and
  API surface, and `row_ids` would have to be modeled as a regular column.
- **External query framework as the query engine:** fast route to SQL, but its scan and pushdown
  interfaces would shape the representation contracts before we understand them.

## Consequences

- Conversion to Arrow later is mechanical, since the layouts are similar.
- We write our own simple operators, which keeps the initial operator surface small.

## Amendments

### 2026-11-01

- `ColumnVec` gains `Dict`: text as `u32` codes into a shared sorted dictionary (a segment's)
  plus batch-local extra strings, so the column path can hand encoded text to kernels
  without materializing strings (Arrow's dictionary arrays; the mapping stays mechanical).
  `Text` therefore has two physical forms.
- `Column` equality is logical (same validity, equal values in valid slots), so a `Dict`
  column equals a `Text` column with the same strings.

### 2026-11-03

- Query results are amended by [ADR-0021](0021-columnar-query-results.md): a `ResultSet` is a
  list of result batches, typed `Column`s **without `row_ids`** (projections and aggregates
  have no row identity). "Every batch carries `row_ids`" now applies to scan batches only;
  `Batch` and the `Reader` trait are unchanged.

### 2026-11-26

Changes from the initial decision:

- `ColumnVec` is the physical vector; `Column` carries the logical `data_type`, and `ColumnVec::Int64` also holds decimal units, days and microseconds ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md) decision 4).
- **Differs from the code, with no later decision:** the "separate validity bitmap" is `Column.validity: Vec<bool>`, one byte per slot.
- **Consequence:** conversion to Arrow is not mechanical as stated; validity needs packing and the logical type sits outside the vector. Whether an Arrow interchange layer is offered remains an open future question.
- Still holds: no Arrow or external query-engine dependency; `Batch { row_ids, columns }`.

### 2026-12-15 — [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)

Caps execution `Batch`es at `8192` rows or `256 KiB` of value bytes via `QueryCtx::batch_builder` with attached RAII memory reservations.

### 2026-12-23 — [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)

Adds `ColumnVec::Array` storing compact binary `ArrayVal` values inside execution `Batch`es.

### 2026-12-30 — [ADR-0127](0127-native-interval-and-time-types.md)

Adds `ColumnVec::Interval` and `PhysicalType::Interval` for 16-byte `(micros, days, months)` calendar intervals.
