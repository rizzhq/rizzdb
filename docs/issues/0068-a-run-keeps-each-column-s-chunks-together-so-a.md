---
id: ISS-0068
title: "A run keeps each column's chunks together, so a cold scan touches few file regions"
status: in-progress
priority: P1
milestone: MS-0006
depends: []
adrs: [ADR-0034]
split-from: ISS-0067
created: 2026-12-04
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
