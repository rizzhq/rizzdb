---
id: ISS-0145
title: "Delta-of-delta timestamp and metric encoding with Zstd compression for OTel tables"
status: planned
priority: P2
milestone: MS-0016
depends: [ISS-0135]
created: 2026-12-07
---

# ISS-0145 — Delta-of-delta timestamp and metric encoding with Zstd compression for OTel tables

## Goal

- In Probe D1 ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), `rizzdb-otel`
  uses ~`138 B/rec` non-WAL (`10.5 MiB` for 80k records, `42.6 MiB` with WAL) vs DuckDB
  `26.4 B/rec` (`2.01 MiB`, 5.2× smaller) and ClickHouse `45.8 B/rec` (`3.50 MiB`, 3.0× smaller).
- Reference: `refs/victoriametrics/lib/encoding/nearest_delta2.go`,
  `refs/victoriametrics/lib/encoding/float.go`, `refs/victoriametrics/lib/mergeset/encoding.go`.
- When closed: column storage adds delta-of-delta encoding for monotonic timestamps (`start_ns`,
  `timestamp_ns`), Gorilla/Zstd compression for `Float64` metric columns, and combines with
  `ISS-0135`/`ISS-0136` to bring OTel non-WAL storage density below `50 B/rec`.
