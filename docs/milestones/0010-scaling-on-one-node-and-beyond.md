---
id: MS-0010
title: "Single-node analytical scaling"
status: planned
created: 2026-12-03
---

# MS-0010 — Single-node analytical scaling

## Goal

Scale single-node HTAP and analytical query execution to match multi-threaded columnar engines
(DuckDB, ClickHouse, and `pg_mooncake` without dual storage or staleness):

- Multi-core parallel (morsel) execution, packed validity, and RLE/DICT encoded filters
  (`ISS-0016`, closing the 2.4–3.9× multi-thread gap vs. DuckDB and `pg_mooncake`);
- Vectorized pipelined multi-way hash joins and join reordering (`ISS-0019`; single-join Grace hash
  join spill already landed in `MS-0041` / `ISS-49xd`, so re-baseline multi-way joins on
  `rizzdb-exec` at activation);
- Whole-buffer SIMD `LIKE` search and zero-copy string-view high-cardinality `GROUP BY`
  (`ISS-0146`);
- Flat hash tables for joins with repeating or sparse keys (`ISS-0105`), improved hash bit-mixing
  in joins and `DISTINCT` (`ISS-0115`), and `LIMIT` early-stop on primary-key range scans
  (`ISS-0k9k`);
- Automatic idle regrouping of insert-only runs into full-size row groups for append-only tables
  (`ISS-0075`).

Before activation, re-measure `ISS-0019`, `ISS-0105`, `ISS-0115`, and `ISS-0146` on the post-`MS-0038`
`rizzdb-exec` engine to drop any sub-items already closed by the new push pipeline.

Primary-follower replication and durability/HA are in `MS-0025`; single-node table partitioning
(`ISS-0020`) is deferred to post-v1 backlog.

Exit criteria and a protocol are set with the user before the milestone becomes active.
