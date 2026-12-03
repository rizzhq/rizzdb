# Phase 62 — Streamed Join Probe Side under an Aggregate (ISS-0034)

- **Status:** Done (2026-12-02)
- **Roadmap item:** ISS-0034 (follow-up ISS-0037: materialized join inputs and aggregation state counted
  against `memory_budget`)
- **Goal:** An aggregate over a join materialized both join inputs and the whole join result
  before folding it. The demo's SQL preset "Category Price Stats" (1M `products` joined with 8
  `categories`, grouped by category) took +50–60 MiB per run and +109 MiB with four at once,
  which is why the demo admits one heavy query at a time and runs with 1 GiB (2026-12-02).

## Behavior

`join.rs`, `Aggregate` over `Join` (no residual join filter), new `join/stream.rs`:

- **Probe side.** It must be a table scan; for `Left`, `Semi` and `Anti` joins it is the left side
  (each left row is decided by its own matches), for `Inner` joins either side. When both sides
  qualify, the larger one by the storage's row estimates (`Reader::table_rows_estimate`; a `WITH`
  virtual table reports its exact row count) is the probe side; without estimates, the side not
  joined on its primary key (a fact table joined with a dimension), else the left side. When no
  side qualifies, the join is evaluated as before.
- **Build side.** Evaluated and pruned to its needed columns as before, then hashed: one
  `i64`-backed key of the same type on both sides hashes the integer, any other keys hash their
  values; `NULL` keys never match. The build columns and the table are counted against
  `join_memory_budget` as in the materializing join.
- **Streaming.** The probe side's physical plan (pruned projection, filters pushed down, the same
  access-path choice) runs one output batch at a time (`exec::run_each`, `FilterProjectOp`); each
  batch is probed, the output columns the aggregate needs are gathered and folded into the
  aggregator, and the batch is dropped before the next one is read. Memory is the build side
  plus one batch.
- **Key lookup.** For an `Inner` join whose build side has at most `KEY_LOOKUP_MAX_KEYS` (1024)
  rows and whose probe side is key-readable (Phase 60), the probe rows are point reads of the build
  side's keys instead of a scan.
- The aggregate's result is the materializing join's: the same joined rows, folded in probe order.

Not changed: a join under a `Project`, `Sort` or `Limit` (its output is materialized anyway), and
joins whose probe candidate is not a table scan (a nested join, a derived table that is not a
`WITH` table).

## Tests

- `sql::aggregates_over_streamed_joins_match_brute_force`: 20,000 lines joined with 30 categories,
  both join orders, `LEFT JOIN` with `NULL` and missing keys, a text key with duplicate build keys;
  all equal to aggregates computed in the test.
- Fast tier unchanged (Phase 60's key-lookup tests included).

## Outcome (1,000,000 products, `--release`, local; RSS)

| Query | Before | After |
| --- | --- | --- |
| "Category Price Stats" | 133 ms, +53–61 MiB | **80–102 ms, +0 MiB** |
| Four "Category Price Stats" at once | +109 MiB | **+1 MiB** |
| "Category Price Stats" + analytics at once | +58 MiB | **+20 MiB** |
| RSS after the heavy-query series | 306 MiB | **243 MiB** |

Not addressed (follow-up ISS-0037): materialized join inputs (a join under `Project` or `Sort`) and
aggregation state are not counted against `memory_budget`.
