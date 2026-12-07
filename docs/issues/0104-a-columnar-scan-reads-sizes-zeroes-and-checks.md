---
id: ISS-0104
title: "A columnar scan reads, sizes, zeroes and checks every chunk again on each scan"
status: done
closed: 2026-12-05
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0094
created: 2026-12-05
adrs: [ADR-0034]
---

# ISS-0104 — A columnar scan reads, sizes, zeroes and checks every chunk again on each scan

## Goal

- A scan of a column-primary table of 1M rows over three integer columns makes about 600
  `pread` and 600 `statx` calls (one of each per chunk), fills each read buffer with zeros
  before the read, and runs CRC-32C over every chunk, on every scan: the chunks are not kept
  between scans (peak RSS 17 MiB). In the profile of `SELECT SUM(a), SUM(b), MAX(c)` after
  ISS-0094 these are about 12 instructions a row for the CRC, 12 for the zeroing and 8 for
  the copy, of about 110 in all, plus the system calls a profile of instructions does not show;
  DuckDB answers from its buffer pool in 3.6 ms (one thread) against 13 ms.
- When closed: a chunk read by a scan is found again by the next scan without a read, a size
  lookup or a second check (the block cache, under its memory bound), the buffer of a read
  is not zeroed first, and the issue records the figure before and after on the engine
  comparison's scan statements. The per-slice lists of a bulk slice (`puts`, `positions`,
  the row ids) are part of the same per-row cost: built only when read.

## Behavior

The class: repeated scans of a few columns of a column-primary table whose scanned columns
are small against the block cache, whatever the table's width or size (a dashboard's
aggregates, a join's small side, a report run again). Results do not change; no setting.

- **A scan leaves the chunks it reads in the block cache** when the chunks it may read (the
  columns asked for, with the sequences, timestamps and kinds chunks of groups that need
  them, over every group of the table's column runs) take at most a quarter of the cache's
  capacity (`SCAN_CACHE_SHARE`, the row scan's rule of ISS-0047 by the scan's own bytes).
  Decided once per scan from the runs' group directories, without a read; the sum stops at
  the first group past the room.
- Such a scan reads a chunk through the cache as a point read does: a hit is used and
  counted as used (it stays), a miss is read, checked in full (every rule, where a scan's
  own read gets the structural check and the fused one) and inserted. A corrupt chunk is
  the error of the full check at the first scan that reads it.
- A scan of more than that reads as before: the cache peeked, never filled, each chunk
  checked structurally and by the fused check.
- The cache's bound is unchanged: kept chunks are charged and evicted as any chunk; a scan
  holds what it held.
- Not done, with the reason, in the Outcome: the read buffer's zeroing and the size lookup
  of a read.

## Tests

- `rizzdb-lsm`: a scan of columns within the room leaves each chunk it read in the cache,
  fully checked, and the next scan reads nothing from the file (`crc_bytes` 0, the same
  rows); at the room and just past it (by the cache's size and by the columns asked for:
  the same table kept for one column and not for all); a scan past the room inserts
  nothing and a point read after it inserts its chunks.
- `rizzdb-lsm`: a corrupt chunk (a flipped byte of a value) under a kept scan is
  `StorageCorrupted`, and nothing of it is in the cache afterwards.
- The scans' results on both paths: the existing differentials (the default cache: small
  test tables are kept; `RIZZDB_LSM_TINY`: mostly not), and
  `cold_column_table_fits_the_cache_at_encoded_size` for the cache's bound.

## Outcome

Delivered: a scan whose columns are small against the block cache reads its chunks through
the cache and leaves them there (`LsmColumnScan::keep_chunks`, `RunHandle::
chunk_for_scan_read` and `scan_chunks` with `keep`, `BlockCache::scan_chunk_room`); ADR-0034
is amended (decision 5, "scans only peek"). A test-only switch (`LsmConfig::scan_chunks`,
`BlockCache::without_scan_chunks`) keeps the tests of the scan's own read, structural and
fused checks and file hints on that path, which small test tables no longer take by
themselves. `rizzdb-bench`'s `eshop_analytics_completes_at_small_scale` asserted the fused
check's counters on scans that are now kept: it asserts that no fused check runs there.

Not done, from the goal:

- The size lookup of a read (`statx` per `pread`): removed in an experiment for reads of at
  most 1 MiB, no measurable change on a scan that is not kept (24.4 against 24.8 ms) or on
  a row scan (223 against 224 ms); the read's contract ("allocates only the bytes
  available") was left as it is.
- The zeroing of the read buffer: a read into unfilled memory needs `unsafe` (an ADR); with
  the chunks kept it is paid once per chunk.
- The per-slice lists of a bulk slice: ISS-0116.

Measured in the session (1M-row comparison table, column-primary, 2 MiB row groups, the
default cache of 128 MiB, one thread, warm, the minimum of two interleaved runs,
milliseconds; DuckDB with `threads=1` from the earlier runs):

| statement | before | after | DuckDB |
|---|---|---|---|
| sum of one column | 4.1 | 3.2 | |
| sum of three columns | 12.1 | 9.4 | 3.6 |
| filter 10 % | 6.4 | 5.2 | |
| filter 50 % | 9.9 | 8.4 | |
| two predicates | 14.2 | 13.4 | |
| `GROUP BY` 10 integers | 7.2 | 5.7 | |
| `GROUP BY` 5 texts | 13.0 | 8.9 | |
| `GROUP BY` 1000 texts | 9.2 | 6.5 | 4.5 |
| `GROUP BY` 100k, first 10 | 56.1 | 49.2 | 25 |
| first 10 by a column | 8.9 | 7.2 | |
| join to 1000 rows | 14.9 | 12.8 | |
| join to 100k rows | 36.5 | 35.1 | |
| ten aggregates over nine columns | 34.6 | 25.1 | |
| 2 000 rows of a key range with a text column | 0.92 | 0.67 | 1.5 |
| point reads, index reads | the same | the same | |

Peak memory of the process over the twelve statements: 33.7 MiB before, 45.1 MiB after (the
kept chunks, inside the cache's bound).

Follow-up: ISS-0116.

**Gates:** pre-push checks (fmt, both clippy runs, `check-disallowed`, `records.py check`,
`nextest --profile ci`: 1417 passed). Full checks: `nextest --workspace` 1629 passed and one
failed, `eshop_analytics_completes_at_small_scale`, which asserted that a scan abandons the
fused check (kept scans no longer take it); the test was updated and its file re-run (18
passed); doc tests; the differentials in release (129 passed); clippy in release; rustdoc
with all features; `RIZZDB_STORAGE=column` (1630 passed, with the updated test);
`RIZZDB_LSM_TINY=1` (1629 passed, the one failure is
`compact_table_rewrites_flushed_runs_into_larger_row_groups`, known as ISS-0080). Not run:
loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc without features,
shellcheck.

