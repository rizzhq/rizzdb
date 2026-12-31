# ADR-0009 — Own lightweight batch type; Arrow interchange later

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0021](0021-columnar-query-results.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md)
- **Note:** validity and Arrow conversion differ from the code
- **Audit (2026-11-26):** Amended by [ADR-0021](0021-columnar-query-results.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md); two points differ from the code. The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Related:** [ADR-0010](0010-p0-data-types.md), README "Query engine", README open question 9

## Context

Operators and representations exchange data in batches. Apache Arrow is the obvious
interchange format and third-party query frameworks are worth evaluating, but both are large dependencies with
their own memory model, and P0 needs only a handful of operators.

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
- We write our own simple operators, which is a small amount of code at P0 scope.

## Amendments (2026-11-01)

- `ColumnVec` gains `Dict`: text as `u32` codes into a shared sorted dictionary (a segment's)
  plus batch-local extra strings, so the column path can hand encoded text to kernels
  without materializing strings (Arrow's dictionary arrays; the mapping stays mechanical).
  `Text` therefore has two physical forms.
- `Column` equality is logical (same validity, equal values in valid slots), so a `Dict`
  column equals a `Text` column with the same strings.

## Amendments (2026-11-03)

- Query results are amended by [ADR-0021](0021-columnar-query-results.md): a `ResultSet` is a
  list of result batches, typed `Column`s **without `row_ids`** (projections and aggregates
  have no row identity). "Every batch carries `row_ids`" now applies to scan batches only;
  `Batch` and the `Reader` trait are unchanged.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- `ColumnVec` is the physical vector; `Column` carries the logical `data_type`, and `ColumnVec::Int64` also holds decimal units, days and microseconds ([ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md) decision 4).
- **Differs from the code, with no later decision:** the "separate validity bitmap" is `Column.validity: Vec<bool>`, one byte per slot.
- **Consequence:** conversion to Arrow is not mechanical as stated; validity needs packing and the logical type sits outside the vector. Whether Arrow is offered is an open P4 question (P2 decision log row 64).
- Still holds: no Arrow or external query-engine dependency; `Batch { row_ids, columns }`.
