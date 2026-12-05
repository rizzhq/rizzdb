---
id: ISS-0102
title: "A scan of a row-primary table loads and walks every block each time"
status: done
closed: 2026-12-05
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0086
created: 2026-12-05
---

# ISS-0102 — A scan of a row-primary table loads and walks every block each time

## Goal

- After ISS-0086 a full scan of a row-primary table of 1M rows and 16 columns takes about
  540 ms whatever it reads (the session's [engine comparison](../experiments/engine-comparison.md):
  the sum of one column 539 ms, SQLite 30 ms, DuckDB 1.5 ms). A profile of `COUNT(*)`: a
  third is the block decode's walk of every value of every row (`skip_row`, for the
  framing check and the cache's size), a tenth the checksum, a sixth the cursor's merge
  with a vector of values per row; the blocks of a table larger than the block cache are
  read, checked and walked again by every scan. The process peaks at 186 MiB (SQLite 26).
- The class: any scan of a row-primary table larger than the block cache.
- When closed, one or more of these, each measured: a scan's block decode does not walk
  the values it does not read (what the walk protects beyond the block's checksum is
  written down first; it is an integrity check, so the decision is recorded in an ADR
  amendment); the cursor builds columns without a vector per row; a column's position in
  a stored row is found without passing the columns before it (a row format change,
  ADR-0015). The comparison's scan class on the row-primary table before and after.

## Notes

- 2026-12-05, an experiment on commit 8b4b155 (the session, the comparison's 1M-row
  row-primary `facts`, `COUNT(*)`, medians, ms): the lazy block decode without its walk
  of every row's values (`skip_row`) takes 420 against 488. The walk is a framing check
  made before any value is read; 12 % does not pay for giving it up, so that option is
  dropped unless the others leave it as the largest part.
- The profile without the walk (instructions): loading blocks 46 % (the checksum 12 %;
  `read_block_bytes` 11 %, most of it a zeroed buffer that the read then fills; the rest
  of the decode 18 %: keys copied, order checked, a cell per entry), the cursor over
  entries 50 % (`fill_entries`; `Block::value_columns` 6.5 % even when no column is
  read; allocation and release about 15 %).
- So the order to try: the cursor's per-row vectors and the call for zero columns, the
  zeroed read buffer, the decode's per-entry cells; then the row format.
- 2026-12-05, counted on the same table: one scan made 50 000 file reads (a read per
  block of about 20 rows); a sampled profile of `COUNT(*)` after the changes below: block
  decode 51 % (the checksum 19 %, the walk 12 %), the cache's insert and the eviction it
  causes 22 %, the read 11 %.

## Behavior

No result, error or scan counter changes (the sequences of a run are still counted as
merged); the class is any scan of a row-primary table:

- The sequences of a block that lie below every other source's head and before the block's
  last sequence are resolved in one run: each by its newest entry at or below the read
  timestamp, a put's read columns decoded from the stored row straight into the output
  columns (no list of heads, of holders or of values per row), the filters tested on the
  appended row. The block's last sequence, and any sequence another source also holds, go
  through the merge as before.
- An entries source reads the blocks it needs ahead in one read: 16 KiB at first, doubling
  to 256 KiB, the blocks that lie one after another in the file; each block is decoded,
  checked and cached from its bytes as before. A cached block is used as before.
- The walk of a stored row (the framing check of a lazy block's decode) reads NULLs,
  booleans, integers, texts, JSON and bytes in place, with the same errors.

## Tests

- `the_walk_of_a_row_equals_the_walk_of_its_values`, `walked_row_slots_into_columns`
  (`rizzdb-log`, properties): the walk against `skip_value` per value on rows, their
  prefixes and changed bytes; the decode into columns against the row.
- `a_row_table_scan_over_runs_equals_the_rows_by_hand` (`rizzdb-query`): a row table over
  two checkpointed runs and the memtable, with updates, deletes, an added column with a
  default, and filters on an output column, a column not output and the added column.
- The differentials (model, SQLite) and the column-scan suites run row tables with tiny
  settings (many blocks, runs and levels).

## Outcome

Delivered: the cursor part of the goal ("the cursor builds columns without a vector per
row") and two costs the measurement showed (a file read per block, a function call per
value in the walk). Not delivered, filed as ISS-0107: the walk itself, the checksum and the
cache's turnover per scan, and the row format; the goal asked for one or more of the three.

**Changed:**

- `LsmColumnScan::entries_run`: the sequences of an entries block below every other head
  and before the block's last one are resolved in one run, a put's columns decoded by
  `Block::append_columns` / `codec::append_walked_row_slots` into the output columns
  (`Column::truncate` takes back a row a filter rejects).
- `RunHandle::read_block_span`, `block_from`, `block_if_cached`: an entries source reads
  ahead 16 KiB doubling to 256 KiB of blocks in one read; the cache is looked up per block
  as before (hits, misses and inserts are counted as before).
- `codec::skip_row` reads the common values in place; the `Reader`'s primitives are inlined.
- A block's key buffer is sized at its decode.

**Measured** (session VM, noisy; the comparison's row-primary `facts`, 1M rows and 16
columns; medians of two interleaved rounds of five runs, ms; before is the binary of
ISS-0094):

| statement | before | after | SQLite | DuckDB |
|---|---|---|---|---|
| `COUNT(*)` | 613 | 318 | | |
| sum of one column | 590 | 336 | 32 | 1.5 |
| sum of three columns | 707 | 404 | 103 | 3.9 |
| filter 50 % | 667 | 406 | 738 | 5.1 |
| GROUP BY 10 integers | 651 | 362 | 58 | 5.9 |
| GROUP BY 5 texts | 934 | 603 | 338 | 7.5 |
| top 10 by a column | 661 | 363 | 67 | 3.6 |
| join to 1000 rows, GROUP BY | 702 | 378 | 1611 | 13 |
| filtered `LIMIT 10` | 0.3 | 0.2 | | |

File reads of one scan: 50 000 → about 500. Instructions of `COUNT(*)`: 4.4 G → 1.9 G a
run. Peak RSS 186 → 191 MiB. The reference figures are from the same session's comparison
run earlier that day.

**Gates:** pre-push checks (1400 tests). Full checks, 2026-12-05: `cargo nextest run
--workspace` 1613 passed; doc tests; the differentials in release 126 passed; release clippy;
rustdoc with all features; `RIZZDB_STORAGE=column` 1613 passed; `RIZZDB_LSM_TINY=1` 1612 passed
and the known failure of ISS-0080 (`compact_table_rewrites_flushed_runs_into_larger_row_groups`).
Not run: loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc without features.
