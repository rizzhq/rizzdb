# 0009. Own lightweight batch type; Arrow and DataFusion later

- **Status:** Accepted (2026-11-01, with the Phase 4 spec)
- **Date:** 2026-10-31
- **Phase / spec:** phase-0 (type), phase-6 (operators)
- **Related:** ADR 0010, README "Query engine", README open question 9

## Context

Operators and representations exchange data in batches. Apache Arrow is the obvious
interchange format and DataFusion is worth evaluating, but both are large dependencies with
their own memory model, and P0 needs only a handful of operators.

## Decision

- `nexdb-core` defines `Batch { row_ids: Vec<RowId>, columns: Vec<ColumnVec> }`, where
  `ColumnVec` is an enum of typed vectors (`Int64(Vec<i64>)`, `Float64`, `Bool`, `Text`,
  `Json`) with a separate validity bitmap.
- Every batch carries `row_ids` so that recheck (ADR 0008) and delta merge (ADR 0007) work on
  any batch.
- Batches are immutable once produced. Selection vectors are used for filtering instead of
  copying.
- No Arrow or DataFusion dependency in P0. Evaluating them is a P1 item with an explicit
  question: can they be adopted without constraining the storage model?

## Alternatives considered

- **Arrow `RecordBatch` from the start:** good ecosystem fit, but heavier compile times and
  API surface, and `row_ids` would have to be modeled as a regular column.
- **DataFusion as the query engine:** fast route to SQL, but its scan and pushdown
  interfaces would shape the representation contracts before we understand them.

## Consequences

- Conversion to Arrow later is mechanical, since the layouts are similar.
- We write our own simple operators in Phase 6, which is a small amount of code at P0 scope.

## Amendments (Phase 7b spec, 2026-11-01)

- `ColumnVec` gains `Dict`: text as `u32` codes into a shared sorted dictionary (a segment's)
  plus batch-local extra strings, so the column path can hand encoded text to kernels
  without materializing strings (Arrow's dictionary arrays; the mapping stays mechanical).
  `Text` therefore has two physical forms.
- `Column` equality is logical (same validity, equal values in valid slots), so a `Dict`
  column equals a `Text` column with the same strings.

## Amendments (Phase 12 spec, 2026-11-03)

- Query results are amended by [ADR 0021](0021-columnar-query-results.md): a `ResultSet` is a
  list of result batches, typed `Column`s **without `row_ids`** (projections and aggregates
  have no row identity). "Every batch carries `row_ids`" now applies to scan batches only;
  `Batch` and the `Reader` trait are unchanged.
