---
id: ISS-0094
title: "Float aggregates, top-N and join gathers of a columnar scan: profile against DuckDB and close the kernels"
status: done
closed: 2026-12-05
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0094 — Float aggregates, top-N and join gathers of a columnar scan: profile against DuckDB and close the kernels

## Goal

- On the simplest columnar scans RizzDB is level with ClickHouse and 3–6 times behind
  DuckDB ([engine comparison](../experiments/engine-comparison.md), column-primary, ms, RizzDB / DuckDB): sum of three columns 24 / 4.8; top 10
  by a column 15 / 3.0; join to 1000 rows with a GROUP BY 31 / 8.1; join to 100k rows 97 / 28.
- When closed: each of these queries is profiled (the query profile, then `perf`) next to
  DuckDB, the issue records where the time goes (batch building, validity, float aggregates
  outside the typed kernel, the top-N's row materialisation, the join's gathers), and the
  costs that are general are removed or filed. Related: ISS-0016 (packed validity, parallel
  execution), ISS-0090.

## Behavior

No result, error or scan counter changes; the classes of work that get cheaper:

- **Every scan or filter of an integer, date, timestamp or decimal column without NULLs**
  (a FOR slot): the deltas are unpacked 64 at a time by a routine of their bit width, and a
  run is checked by its extreme deltas (the bias keeps the order of `i64`, so the extremes
  decide G7 and G12 for all of it and are what the fused check folds). A run that fails is
  read again value by value: the same error at the same value, after the same values.
- **A range filter on such a column** keeps its rows without a branch per value.
- **Aggregates without GROUP BY** (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX` of integers and floats)
  over a batch whose rows are all folded: the columns are read in place, with no row list and
  no group per row. A float sum still adds in row order.
- A bulk slice of a row group builds no list it does not read.

## Tests

- `block_unpacking_equals_the_values_one_by_one` (`rizzdb-lsm`): hand-built FOR chunks of every
  width 0–64, two types, canonical and with a G7 or G12 violation inside a block, read whole
  and in slices off a byte and off a block, against `get` per value (values before the error,
  the error). The existing `word_wise_unpacking_equals_byte_wise` and the `select_i64` oracles
  cover the fused check and the filter.
- `aggregates_without_group_by` (`rizzdb-query`): every aggregate over integers, floats and a
  text, with and without NULLs, next to a DISTINCT aggregate, under a filter and over no row.
- The differentials (model, SQLite) run the same statements on other data.

## Outcome

Delivered as specified, plus three things the profiles showed: a top-K bound, a dense join
table, and BOOL and FLOAT slots decoded in one loop.

**Where the time went** (callgrind, 1M rows, column-primary, instructions a value or row;
DuckDB with one thread is as fast as with four on these statements, so the gap is in the
kernels, not in parallel execution):

- Sum of three columns: decode of a FOR slot 51 a value (a check, a fold and a `push` per
  value), the per-row sum 22 and extreme 24 (a row list, a group per row, validity, a
  128-bit add), about 60 a row around them (lists per slice, a zeroed buffer, CRC, copies).
- Top 10: 90 a row comparing each row with the worst kept one through `Value`.
- Join to 1000 rows: 84 a row in the probe (a hash map of row lists, two pushes with an
  `Option`), 19 reading the key, 40 gathering columns the join kept whole.
- Two predicates: 74 a value decoding a BOOL slot one value at a time.

**Changed:**

- `ValueChunk::unpack_for` unpacks 64 deltas by a routine of their width (`unpack_width`,
  1–56 bits) and checks a run by its extreme deltas; `decode_range` extends the column from
  the run; `select_i64` keeps rows without a branch. BOOL and FLOAT slots without NULLs
  decode in one loop.
- `Aggregator::fold_rows` folds a whole batch of a query without GROUP BY in place
  (`accumulate_all`, `Extremes::accumulate_all`); a grouped integer sum over every row of a
  column without NULLs skips the row list; a dictionary key's groups come from the codes in
  place.
- `TopKOp` rejects a row whose first key (an integer) is beyond the worst kept one by one
  comparison.
- `BuildTable::Dense`: unique integer build keys within four slots a key are an array of
  build rows; an inner probe by integers without NULLs writes pairs without a branch, and
  probe columns are passed as they are when the join keeps every row once.
- A bulk slice builds its put list without a check per element and no kept list it does
  not read.

**Measured** (session VM, 4 vCPU and noisy; 1M rows, column-primary; median of three
interleaved rounds of nine runs, ms; before is the binary of 8b4b155 — for the two text
GROUP BYs it also lacks ISS-0099; DuckDB with one thread, from the same session):

| statement | before | after | DuckDB |
|---|---|---|---|
| sum of one column | 7.6 | 4.8 | 1.4 |
| sum of three columns | 30.2 | 16.1 | 3.6 |
| filter 10 % | 9.5 | 10.3 | 3.2 |
| filter 50 % | 20.1 | 11.4 | 3.2 |
| two predicates (BOOL and integer) | 24.4 | 16.3 | 3.3 |
| GROUP BY 10 integers | 12.7 | 10.1 | 5.9 |
| top 10 by a column | 17.4 | 9.5 | 3.6 |
| join to 1000 rows, GROUP BY | 30.7 | 15.4 | 8.5 |
| join to 100k rows, GROUP BY | 76.1 | 41.2 | 26.1 |
| GROUP BY 100k integers, top 10 | 82.5 | 79.9 | 25.1 |

Quiet single runs gave 12.6–13.2 for the sum of three columns and 7.6–7.9 for GROUP BY 10
integers. The filter of 10 % is unchanged within the noise. Instructions for the sum of three
columns: 307M → 174M a run. The comparison on Cloud Run was not re-run.

**Left, filed:** every scan reads, sizes, zeroes and checks each chunk again, and the lists
per slice (ISS-0104); joins by repeated or sparse keys and the other join kinds (ISS-0105);
grouped `MIN` / `MAX` and float sums (ISS-0106); many groups (ISS-0084); packed validity and
parallel execution (ISS-0016).

**Gates:** pre-push checks; full checks: `cargo nextest run --workspace` 1610 passed, doc
tests, release differentials 126 passed, release clippy, rustdoc with all features,
`RIZZDB_STORAGE=column` 1610 passed, `RIZZDB_LSM_TINY=1` 1609 passed and the known failure
`compact_table_rewrites_flushed_runs_into_larger_row_groups` (ISS-0080). Not run: loom, `check-bench-plain.py`, the
per-crate `cargo check`, rustdoc without features.
