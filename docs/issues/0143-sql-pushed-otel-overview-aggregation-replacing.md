---
id: ISS-0143
title: "SQL-pushed OTel overview aggregation replacing 50k-row client-side scan"
status: planned
priority: P1
milestone: MS-0016
depends: []
created: 2026-12-07
---

# ISS-0143 — SQL-pushed OTel overview aggregation replacing 50k-row client-side scan

## Goal

- In Probe D1 ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), `GET /api/otel/overview`
  takes `173.2 ms` on 20k spans vs `2.2 ms` on DuckDB (**79× slower**) and `5.0 ms` on ClickHouse
  (**35× slower**).
- Root cause: `OtelStore::overview` (`crates/rizzdb-otel/src/store.rs:483`) runs `SELECT <10 columns>
  FROM otel_spans WHERE start_ns >= $1 ORDER BY start_ns DESC LIMIT 50000` and materializes all
  rows into Rust heap collections to compute request counts, error rates, route rollups, and
  30 time-buckets in a Rust loop.
- When closed: summary KPIs, per-route counts/averages/error counts, and time-bucketed rollups run
  as pushed columnar SQL `GROUP BY` queries (with bounded quantile sampling/histograms for p50/p95/p99),
  bringing `overview` from `173 ms` to `<8 ms` on 20k–100k spans.
