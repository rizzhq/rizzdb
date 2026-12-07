---
id: ISS-0083
title: "A scan reads one column's chunks of a cluster's groups in one file read"
status: done
priority: P2
milestone: MS-0014
depends: []
split-from: ISS-0068
created: 2026-12-04
closed: 2026-12-07
---

# ISS-0083 — A scan reads one column's chunks of a cluster's groups in one file read

## Goal

- Since ISS-0068 the chunks of one column of a cluster's groups lie next to each other, but a
  scan still reads them group by group: one file read per chunk (or per run of chunks that
  lie together within a group). Figure (job run `an-5ee1137-1`, cold instance): the demo's
  laptops aggregate makes 1242 file reads for 9 file regions, the stats aggregate 828.
- Each read is cheap once its region is loaded (about 37 us on Cloud Run), so the cost is
  some tens of ms of a cold scan and nothing warm (the chunk cache). DuckDB makes 16 reads for
  the stats query.
- When closed: a scan that will read a column's chunks of several consecutive groups of a
  cluster reads them in one file read (bounded in bytes), with the same chunks, checks and
  cache entries; measured on a cold scan of few columns and on a selective scan that skips
  groups.

## Outcome

- Exposed `RunHandle::cluster_bounds(g)` (`crates/rizzdb-lsm/src/run/handle.rs`) returning the group range `first..end` of a multi-group cluster.
- Added `RunHandle::CLUSTER_READ_MAX_BYTES` (1 MiB), `RunHandle::peek_scan_chunk`, `RunHandle::read_cluster_column_bytes`, and `RunHandle::check_prefetched_chunk` (`crates/rizzdb-lsm/src/run/fetch.rs`): on a cache miss for a chunk of one column inside a multi-group cluster, consecutive uncached non-excluded groups' chunks for that column are read in one bounded `file_read_at` (stopping before large gaps left by zone-skipped groups so excluded groups are never read), sliced immediately into per-group `Arc<[u8]>` buffers, and validated/cached lazily via the exact same `check_chunk` and `BlockCache::insert_chunk` path when each group is consumed.
- Wired bounded cluster prefetch into `GroupSource` and `LsmColumnScan::read_loaded_chunk` (`crates/rizzdb-lsm/src/colscan/group.rs`, `crates/rizzdb-lsm/src/colscan/mod.rs`), enforcing a per-scan total budget of `CLUSTER_READ_MAX_BYTES` divided across active `GroupSource`s and clearing prefetched bytes immediately on consumption or cluster/run exit.
- Verified with `rizzdb-lsm` (152/152), `rizzdb-txn::colscan_tests` (43/43 including `scan_equals_merge_all`), and `rizzdb-txn::column_scan` (13/13 including `a_cluster_s_column_chunks_are_read_together` in both debug and release, plus both scan memory-bound tests).
- Measured (release `rizzdb-server`, cold reopen with empty block cache):
  - 500k-row 9-column table (`SELECT cat, COUNT(*), SUM(price) GROUP BY cat`): **1,380 chunks** read in **28 `file_reads`** (**49.3× reduction** vs 1 per chunk), warm re-scan **0 `file_reads`** (identical 1,380 chunks cached).
  - 500k-row 4-column filtered aggregate (`WHERE cat = 3 AND stock = 1 GROUP BY brand`): **2,760 chunks** read in **56 `file_reads`** (**49.3× reduction**), warm re-scan **0 `file_reads`**.
  - Release unit test (32 groups in 1 cluster, 2 columns = 64 chunks): **2 `file_reads`** cold, **0 `file_reads`** warm, and **2 `file_reads`** on a selective zone-skipping scan (25 of 32 groups skipped without reading them).

