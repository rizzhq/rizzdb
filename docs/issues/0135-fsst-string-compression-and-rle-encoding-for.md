---
id: ISS-0135
title: "FSST string compression and RLE encoding for column-primary chunks"
status: planned
priority: P1
milestone: MS-0014
depends: []
created: 2026-12-07
---

# ISS-0135 — FSST string compression and RLE encoding for column-primary chunks

## Goal

- Column-primary `.run` files currently have no string compression for `PLAIN` chunks and RLE
  (`Encoding::Rle = 6` in `crates/rizzdb-lsm/src/encoding.rs`) is unimplemented. In Probe C
  ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), 1M `facts` take `283.9 MiB`
  on RizzDB-col vs `138.0 MiB` on DuckDB and `88.3 MiB` on ClickHouse, with `5.09×` raw zlib-1
  headroom (`55.3 MiB`); on 10M `order_lines` (`issue-13-results.md`), RizzDB takes `666.3 MiB`
  vs DuckDB `185.0 MiB` (3.6×).
- Reference: `refs/fsst/fsst.h` / `refs/fsst/fsst.cpp` (random-access symbol-table string
  compression), `refs/duckdb/src/storage/compression/dict_fsst.cpp`, `refs/duckdb/src/storage/compression/rle.cpp`.
- When closed: column run format supports FSST-compressed text/JSON chunks (with single-value
  random access and equality/prefix evaluation) and `Encoding::Rle` for sorted/low-run integer and
  boolean columns, reducing column-primary disk size by ≥ 2.5× without regressing warm scan speed.
