# ADR-0009 — Own lightweight batch type; Arrow interchange later

- **Status:** accepted
- **Created:** 2026-10-31
- **Related:** [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)

## Context

Operators and representations exchange data in batches. Apache Arrow is the obvious
interchange format and third-party query frameworks are worth evaluating, but both are large dependencies with
their own memory model, whereas the initial engine needs only a handful of operators.

## Decision

- `rizzdb-core` defines `Batch { row_ids: Vec<RowId>, columns: Vec<ColumnVec> }`, where
  `ColumnVec` is an enum of typed vectors (`Int64(Vec<i64>)`, `Float64`, `Bool`, `Text`,
  `Json`) with a separate validity bitmap.
- Every batch carries `row_ids` so that recheck ([ADR-0008](0008-bitmap-index-candidate-superset.md)) and delta merge ([Storage & WAL](../internals/storage-and-wal.md)) work on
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

*Current specification:* [Query Execution](../internals/query-execution.md).
