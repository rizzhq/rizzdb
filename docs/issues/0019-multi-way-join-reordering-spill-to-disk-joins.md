---
id: ISS-0019
title: "Multi-way join reordering & spill-to-disk joins"
status: planned
priority: P1
milestone: MS-0010
depends: [ISS-0003]
---

# ISS-0019 — Multi-way join reordering & spill-to-disk joins

## Goal

- Vectorized pipelined multi-way hash joins, join reordering, and DuckDB join differentials
  (single-join Grace hash join spill landed in `MS-0041` / `ISS-49xd`; verify multi-way spill
  composition under `MemoryManager` alongside join reordering).
- Measured in Probe C of the 2026-12-07 audit ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)):
  a 3-way star join (`facts` 1M ⋈ `dims` 1k ⋈ `big_dims` 100k + `GROUP BY`) took `1,957 ms` on
  RizzDB-col (`1,740 ms` row) vs `32.4 ms` on DuckDB 1t (**60× slower**) and `152.2 ms` on
  ClickHouse 1t (**12.9× slower**), whereas 2-way joins were within `1.2×` of DuckDB (`MS-0008`).
  Re-baseline on `rizzdb-exec` at `MS-0010` activation; target `<60 ms` (1t) via pipelined
  vectorized hash-join probes without row-by-row intermediate materialization.
