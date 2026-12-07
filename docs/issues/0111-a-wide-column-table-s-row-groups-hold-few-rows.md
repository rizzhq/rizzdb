---
id: ISS-0111
title: "A wide column table's row groups hold few rows, so a scan pays each dictionary many times"
status: done
closed: 2026-12-05
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0099
created: 2026-12-05
adrs: [ADR-0034]
---

# ISS-0111 — A wide column table's row groups hold few rows, so a scan pays each dictionary many times

## Goal

- A row group of a level 1 run closes at 65 536 entries or an estimated 512 KiB (ADR-0034
  decision 3), whichever comes first. The bytes are the row's, so a table of 15 columns
  closes its groups at about 4 200 rows and one of 60 columns at about 1 000: every cost a
  scan pays per group is paid that often, whatever the columns read. The largest is a DICT
  Text slot's dictionary (ISS-0099): a slot of 1 000 distinct values has one entry per four
  rows, built (one allocation an entry) and merged by the aggregate (one hash and compare an
  entry) 240 times in a scan of 1M rows.
- Measured (2026-12-05, the comparison's 1M rows, column-primary, the session, min of 600
  runs): `SELECT tag, COUNT(*) FROM facts GROUP BY tag` (1 000 texts) 31 ms, DuckDB on one
  thread 4.5 ms. A profile (102 samples): the dictionary build 31, the aggregate's merge of
  dictionaries and its frees about 30, the codes' decode 10 (one slot at a time,
  `unpack_one`).
- The class: scans of column-primary tables with many columns or wide rows, most of all
  those that read a text column of some hundreds of distinct values or more (`GROUP BY`,
  `DISTINCT`, joins, filters on it).
- When closed: the deep group's byte bound is larger, with the memory bounds that follow
  from it stated; a chunk's codes are decoded a block at a time; the issue records the
  comparison's statements before and after, the point and range reads included.

## Behavior

- A row group written into level 1 and below closes at 65 536 entries or an estimated
  2 MiB (it was 512 KiB): `DEFAULT_GROUP_BYTES = [64 KiB, 2 MiB]`. Flush, spill and level 0
  outputs keep 4 096 entries or 64 KiB, the tiny settings theirs. A setting of the writer:
  runs written before are read as they are, and a compaction that rewrites them writes the
  new size.
- What grows with it (ADR-0034, amendment of this date): a scan holds at most one group's
  needed chunks per source, so at most 2 MiB per deep source when every column is read
  (512 KiB before); a cold point read of a column-primary table reads at most one chunk per
  needed column, 2 MiB per group in all; a compaction holds one group per input. The run
  writer's cluster (8 MiB) and the block cache's bound do not change.
- The block cache chooses an entry's shard by its whole key (file, offset and part; it was
  file and offset, so a group's chunks shared one shard of 16): groups that are large
  against a shard still fill the cache evenly. With a cache, the deep bound is at most a
  quarter of a shard (2 MiB at the default memory budget of 256 MiB, less below it) and
  never below the shallow bound, so a group's chunks are cached whatever the budget.
- `ValueChunk::decode_codes` on a chunk without NULLs unpacks 64 codes at a time
  (`unpack_block`), checks the block by its greatest code (G-rule of the code range), folds
  the block's used codes, least and greatest into the fused check, and appends the codes. A
  block whose greatest code is out of range, a chunk with NULLs, the slots before a multiple
  of 8 and the tail go slot by slot as before: the result and the error are the same.

- A group's dictionary is taken from the group before it in the same source when the
  chunk's dictionary bytes (the offsets and the entries) are the same bytes: nothing is
  built, and the batches of both groups hold one dictionary, so an operator that keeps
  state per dictionary (the aggregate's group per code) keeps it across the groups. The
  scan keeps the last dictionary's entries and a copy of its bytes per slot and source (a
  few KiB for some thousand entries), not its chunk. A dictionary that differs in one byte
  is built as before. This is why the group size matters twice: a group of 4 200 rows
  rarely holds every one of 1 000 values, a group of 17 000 does.

## Tests

- `rizzdb-lsm` `encoding`: a chunk with the last chunk's dictionary bytes shares its entries
  (pointer equal) and decodes its own values through them; a chunk with other entries, or
  with the same text cut at other offsets, builds its own.

- `rizzdb-lsm` `encoding`: for random DICT Text chunks (1 to 3 000 slots, with and without
  NULLs, dictionaries of 1 to 600 entries) and random ranges, `decode_codes` gives the
  column `decode_range` gives, and the fused check passes on a full read; a chunk with one
  code out of range fails the same way from both.
- `rizzdb` `facade_and_server`: a table with the default settings whose rows fill more than
  512 KiB and less than 2 MiB is one group after `compact_table` (the scan's chunks read).
  The scan's memory bound tests keep their own `group_bytes`.
- The differentials and the model tests cover scans over the new group size unchanged.

## Outcome

Delivered as specified (2026-12-05): the deep bound of 2 MiB (ADR-0034, amendment of this
date), the dictionary shared across groups, the block decode of codes. A test that pinned
group sizes at 512 KiB (`estimate_closes_groups_deterministically`) now pins the new ones.

Measured in the session (the comparison's 1M rows, column-primary, min of two interleaved
runs of each plan, ms; before: the data and binary of ISS-0047; after: the data loaded
again by the new binary):

| statement | before | after | DuckDB (1 thread) |
|---|---|---|---|
| `GROUP BY` 1 000 texts | 32.6 | 9.1 | 4.5 |
| `GROUP BY` text and integer, 1 000 x 10 groups | 109 | 83 | 21 |
| `GROUP BY` 5 texts | 15.9 | 12.8 | |
| 2 keys, 50 groups, `MIN`, `MAX` | 31.9 | 28.7 | 15 |
| sum of one column | 4.5 | 4.0 | |
| sum of three columns | 12.7 | 11.5 | 3.6 |
| filter 10 % / 50 % | 7.2 / 10.9 | 6.3 / 10.1 | |
| join to 1 000 / 100k rows | 15.6 / 37.2 | 14.3 / 35.5 | |
| `COUNT(*)` of 100k rows | 0.51 | 0.38 | |
| one row, ten rows by key, all columns | 0.02, 0.07 | 0.02, 0.07 | |
| 2 000 rows of a key range with text | 4.1 | 4.3 | 1.5 |
| lookup by a secondary index | 0.55 | 0.46 | |

The parts apart, on `GROUP BY` 1 000 texts: the block decode alone 32.6 to 30.8; groups of
2 MiB with it 13.9 (8 MiB: 10.1); the shared dictionary on top 8.8 at 2 MiB and 8.0 at
8 MiB, and nothing at 512 KiB (a group of 4 200 rows holds about 985 of the 1 000 values,
so its dictionary differs from the last one's). Peak RSS of the scan plans is the same
(17 to 40 MiB); a plan of point reads holds 40 MiB against 36 (larger chunks in the cache,
under its bound).

The full checks found the cache's part in this: a group's chunks shared one of the cache's
16 shards, so a table of 34 MB in 17 groups of 2 MiB kept only 24 MB resident in a cache of
128 MiB (`cold_column_table_fits_the_cache_at_encoded_size`); the shard is now chosen by the
whole key and the deep bound follows the shard's size at small memory budgets.

Found on the way and filed: a key range of a column-primary table reads row by row
(ISS-0112: 20 ms for `COUNT(*)` over 10 000 keys, DuckDB 0.7).

**Gates:** pre-push checks (fmt, both clippy runs, `check-disallowed`, `records.py check`,
nextest `ci`: 1409 passed). Full checks on the final tree: nextest 1622 passed; doc tests;
the differentials in release (126 passed); clippy in release; rustdoc with all features;
`RIZZDB_STORAGE=column` 1622 passed; `RIZZDB_LSM_TINY=1` 1621 passed and 1 failed
(`compact_table_rewrites_flushed_runs_into_larger_row_groups`, the known ISS-0080). The
statements were measured again after the cache's shard change, within noise of the table.
Not run: loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc without
features, shellcheck.
