---
id: ISS-0083
title: "A scan reads one column's chunks of a cluster's groups in one file read"
status: planned
priority: P2
milestone: MS-0014
depends: []
split-from: ISS-0068
created: 2026-12-04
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
