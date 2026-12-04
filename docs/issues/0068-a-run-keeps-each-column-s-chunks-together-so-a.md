---
id: ISS-0068
title: "A run keeps each column's chunks together, so a cold scan touches few file regions"
status: done
priority: P1
milestone: MS-0006
depends: []
adrs: [ADR-0034]
split-from: ISS-0067
created: 2026-12-04
closed: 2026-12-04
---

# ISS-0068 — A run keeps each column's chunks together, so a cold scan touches few file regions

## Goal

- A column run writes its row groups one after another, and a group holds every column's
  chunk. A scan of a few columns of a table that is not in memory therefore reads a little
  from every part of every run file. Where a first read of a file region costs a fixed time
  whatever its size (a lazily loaded disk image, object or network block storage, a cold page
  cache with read-ahead), the scan pays for the whole table's regions, not for the bytes it
  needs.
- The figures (ISS-0067, a Cloud Run instance's image, 1 MiB regions, about 12 ms a first
  touch, about 2 ms a region on 8 threads): an aggregate over 2 of 23 columns of 1M rows reads
  1.9 MB but touches about 110 regions, 320 ms of its 400 ms; 13 regions cost 28 ms, 26 cost
  54 ms. DuckDB, whose file keeps a column's blocks together, makes 16 reads for the query.
- When closed: a column run keeps the chunks of one column of consecutive groups next to each
  other (a *cluster* of groups, at most `cluster_bytes`), so a scan of a few columns touches a
  few ranges per cluster; reads return the same bytes, and runs written before the change are
  read as they are.

The class of workloads: column scans and aggregates over a few columns of a column-primary
table that is larger than memory or not yet cached. The cost: a read of whole rows that is
not cached (a point read of every column, a fetch by row id) finds its chunks in up to as many
places as it reads columns, where it found them side by side.

## Behavior

- **Layout.** The writer of a column run keeps the encoded groups it closes in memory until
  they hold `cluster_bytes` (the next group would pass it) or the run ends, then writes them
  as one cluster: chunk 0 (sequences) of each group in order, then chunk 1 of each, and so
  on through the value slots. A cluster occupies exactly the bytes its groups would have, at
  the place they would have been: the index entry of a group keeps its offset and length (the
  group's *logical* range), the file's length and every other block are unchanged.
- **Directory.** A group's directory entry gains flag bit 8, `clustered`: the group belongs to
  the cluster of the group before it. Group 0 never has it. A run without the flag is the
  layout as it was (each group a cluster of its own), so runs written before are read
  unchanged; a build from before this change refuses a run with the flag (an unknown flag,
  rule G2) and so never misreads one.
- **Reads.** The handle places chunk `c` of group `g` at the cluster's start plus the lengths
  of the chunks before it in the cluster's order. Every read of a chunk, a hint, a chunk's
  cache key and the checks are by group and chunk as before. Reads that took several chunks
  of a group in one read take them in one read only where they lie together in the file. A
  group read whole (run cursors: compactions, row reads without the cache, checks) is
  assembled from its chunks.
- **Setting.** `LsmConfig::cluster_bytes`: 8 MiB by default, 16 KiB under tiny settings, 0 for
  no clusters. The writer's memory grows by at most `cluster_bytes` plus one group per run
  being written.
- **Not changed:** the group's content, sizes and directory fields, the chunk format and CRCs,
  the index, filter and properties, the scan's and the compaction's results.

## Tests

- `rizzdb-lsm` unit and integration tests: a run of several clusters (tiny `cluster_bytes`)
  with groups of different slot counts and with absent kinds chunks reads back chunk by
  chunk and group by group equal to the same entries written with `cluster_bytes = 0`; the
  file is the same length; a chunk's place is where the layout says (the bytes at
  `chunk_offset` decode as that chunk).
- A cluster never passes `cluster_bytes` unless one group does; the last cluster is written
  at finish; group 0 of a run has no flag; a directory with the flag on group 0 is refused.
- Corruption: a flipped byte in a clustered chunk is reported for its group and chunk.
- The differentials and the campaign run with tiny settings (`RIZZDB_LSM_TINY=1`), so with
  clusters of a few groups, and with the default.
- Data other than the measured case: the existing column table suites (orders, order lines,
  wide and narrow rows, schema changes, tombstones, continued sequences).

## Outcome

The layout was delivered as specified (ADR-0034, amendment of 2026-12-04). Two things were
added, both found by measuring the deployed demo, where the analytics page's first request
had become slower (438 ms; 227-317 ms on earlier builds):

- **A point read hints its row's chunks.** A row of a clustered group has each column's chunk
  in another place. The chunks a point read still needs are hinted together before they are
  read (`Touched::value`); a group that lies in one piece is not hinted.
- **A join's primary-key lookups are one batch.** A join that looks its other side up by
  primary key read one row per key, and each read took the whole row (to fill the row cache,
  ISS-0082). `Txn::get_many_by_pk_projected` finds the keys' rows, then reads them as one
  projected batch (`get_many_columns`), which hints its reads ahead. A transaction with
  buffered writes reads key by key as before. This is not a layout matter, but it is the same
  cost (reads that wait on the disk one after another) and the layout made it visible.

**File regions touched by a first request** (the session, `strace` of the demo server on a
copy of the 1M-product database, distinct 1 MiB regions of run files):

| Request | Old layout | Clusters | With the batch lookup |
| --- | --- | --- | --- |
| stats aggregate (2 of 23 columns) | 61 | 9 | 9 |
| laptops aggregate | 61 | 9 | 9 |
| search, price descending | 62 | 13 | 13 |
| category page | 4 | 4 | 4 |
| product by id | 3 | 7 | 7 |
| analytics page | 23 | 40 | 30 |

The cost named in the goal is the `product` row: a whole row by key now touches 7 regions
where it touched 3.

**First request of a fresh instance** (the measurement job of ISS-0067: 1 vCPU, 512 MiB,
gen2, `europe-west1`, three instances per mode, engine ms, median and readings):

| Mode | Old layout, e0e49e5 | Clusters, ee1b91d | 2140d1f (hint) | 5ee1137 (batch) |
| --- | --- | --- | --- | --- |
| stats | 421 | 167 | 175 | 164 (139, 164, 168) |
| laptops | 417 | 176 | 215 | 189 (178, 189, 222) |
| search, price descending | 400 | 158 | 171 | 198 (173, 198, 213) |
| product by id | 3 | 38 | 38 | 50 (46, 50, 76) |
| analytics page | not measured | not measured | 375 (351, 375, 441) | 280 (254, 280, 315) |
| DuckDB stats / laptops / point | 242 / 275 / 180 | | 207 / 306 / 179 | 166 / 244 / 164 |

Runs `e2-e0e49e5-1`, `cl-ee1b91d-1`, `an-2140d1f-1`, `an-5ee1137-1`. The readings of one mode
differ by 20-40 % between instances, so the last three columns do not differ for the scans.
The old layout's product read (3 ms) had its regions loaded by the open; the analytics page
makes 70 file reads where it made 270.

**Deployed demo**, MS-0006's protocol (`scripts/demo-measure.py`, workflow run 47376224252,
5ee1137), against the run before the issue where it was measured:

| Criterion | Before | After |
| --- | --- | --- |
| E2 preset stats | 292 ms | 165 ms |
| E2 preset laptops | 335 ms | 237 ms |
| E2 analytics | 227-317 ms | 293 ms (293, 262, 324) |
| E2, every request | missed (laptops) | met |
| E3, E4, E5 | met | met (peak RSS 320.9 MiB) |
| E1 | | median 1747 ms; one start of 60 took 6034 ms (limit 6000) |

A second run of E1 alone, an hour after the deploy (run 47380298745, 10 starts): median
1977 ms, slowest 2932 ms. The run of 60 starts began 25 minutes after the deploy and its slow
start was the eighth; the run before it (e485e8c, minutes after its deploy) had two starts of
8.5 s and 22.5 s. Whether E1 holds is for the milestone's outcome, not this issue.

**Writes.** Seeding 1M products took 80 s with clusters and 83 s without (the session, one
run each): no difference seen. The writer holds one cluster (8 MiB) per run being written.

**Gates.** `cargo nextest run --workspace` (1588 passed), the release differentials (121),
`RIZZDB_STORAGE=column`, `RIZZDB_LSM_TINY=1` (one failure, on main before this issue:
ISS-0080), doc tests, release clippy, `check-bench-plain.py`, `cargo doc`. Not run: the loom
tests and the per-crate `cargo check` (no lock or crate boundary changed). shellcheck not run.

**Follow-ups.** ISS-0082 (a projected point read of a column table reads the whole row),
ISS-0083 (one read for a column's chunks of several groups: the laptops aggregate makes 1242
file reads), ISS-0084 (the analytics page's GROUP BY takes 85-105 ms of CPU; E2's margin on
that page is thin), ISS-0080 (the tiny-settings test failure).
