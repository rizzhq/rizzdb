---
id: ISS-0146
title: "Whole-buffer SIMD LIKE search and zero-copy string-view high-cardinality GROUP BY"
status: planned
priority: P1
milestone: MS-0010
depends: []
created: 2026-12-07
---

# ISS-0146 — Whole-buffer SIMD LIKE search and zero-copy string-view high-cardinality GROUP BY

## Goal

- In Probe C ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), two high-cardinality
  `PLAIN` text scans showed 5–10× gaps against DuckDB and ClickHouse:
  1. `LIKE '%special_needle_99%'` over 1M × 115 B JSON strings (`115 MB` PLAIN text): RizzDB-col
     `859.8 ms` vs ClickHouse 1t `90.3 ms` (9.5×) / 2t `49.3 ms` (17.4×) and DuckDB 1t `155.5 ms`
     (5.5×).
  2. `GROUP BY tag` with 50k distinct strings (`PLAIN` text): RizzDB-col `538.5 ms` vs ClickHouse
     1t `98.3 ms` (5.5×) and DuckDB 1t `113.5 ms` (4.7×) / 2t `64.5 ms` (8.3×).
- Reference: `refs/clickhouse/src/Common/Volnitsky.h` and `refs/clickhouse/src/Functions/MatchImpl.h`
  (whole-buffer substring scan mapping byte hits back to row offsets),
  `refs/duckdb/src/execution/aggregate_hashtable.cpp` (inlined German-string / zero-copy byte-slice
  group keys without per-row `Arc<str>` allocation).
- When closed: `PLAIN` text substring `LIKE` scans the contiguous chunk byte buffer once via SIMD
  `memmem`/Volnitsky and maps matching byte offsets back to row indices via the offsets array;
  high-cardinality `PLAIN` text `GROUP BY` probes hash tables on borrowed `&[u8]` slices (storing
  only distinct group strings in an arena), targeting `<120 ms` (1t) on both queries.
