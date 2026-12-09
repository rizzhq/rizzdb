---
id: ISS-0143
title: "SQL-pushed OTel overview aggregation replacing 50k-row client-side scan"
status: done
priority: P1
milestone: MS-0016
depends: []
created: 2026-12-07
adrs: [ADR-0047]
closed: 2026-12-09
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

## Behavior

- `OtelStore::overview(window_secs, service)` replaces its 50,000-row `ORDER BY start_ns DESC LIMIT 50000`
  client-side materialization and `BTreeSet<(String, String)>` parent-tracking loop with pushed
  vectorized columnar SQL `GROUP BY` queries (executing through `rizzdb-query`'s `vec_expr`
  columnar aggregator on a single `Connection` snapshot with pre-prepared statements):
  1. **Services & span/DB KPI rollup:** `SELECT service, COUNT(*), SUM(CASE WHEN name LIKE 'rizzdb.%' THEN 1 ELSE 0 END), SUM(CASE WHEN name LIKE 'rizzdb.%' THEN duration_us ELSE 0 END) FROM otel_spans WHERE start_ns >= $1 GROUP BY service`.
  2. **Time-bucketed entry-span KPIs & bounded log-histogram:** groups entry spans
     (`parent_span_id = '' OR kind = 2 OR http_route != ''`) by `bucket_idx = (start_ns - $1) / $2`
     and a 32-bin logarithmic `duration_us` histogram bucket (`lat_bin`), aggregating `COUNT(*)`,
     error count (`status_code = 2 OR http_status >= 500`), `SUM(duration_us)`, `MIN(duration_us)`,
     and `MAX(duration_us)`. From these ≤1,152 tiny integer rows, computes exact `total_requests`,
     `error_requests`, `error_rate_pct`, `avg_ms`, per-bucket `requests`/`errors`, and bounded
     interpolated `p50_ms`/`p95_ms`/`p99_ms` (exact down to 1 µs for single-span bins via
     `[min_us, max_us]`, `<5%` error on dense distributions across `0.05 ms..60 s`).
  3. **Per-bucket DB latency:** `SELECT (start_ns - $1) / $2, COUNT(*), SUM(duration_us) FROM otel_spans WHERE start_ns >= $1 [AND service = $3] AND name LIKE 'rizzdb.%' GROUP BY (start_ns - $1) / $2`.
  4. **Per-route rollup & quantiles:** groups entry spans by normalized `(route_method, route_target, lat_bin)` using `CASE WHEN http_route != '' THEN http_method ELSE '' END` and `CASE WHEN http_route != '' THEN http_route ELSE name END`, computing exact per-route counts, errors, and interpolated `p50_ms`/`p95_ms`/`p99_ms`, sorted descending by `requests` and truncated to top 20.
  5. **Single-pass logs count & errors:** combines `total_logs` and `error_logs` (`severity_num >= 17`) into one SQL query on `otel_logs` instead of two separate scans.
- Removes the `max_scan_rows` 50k truncation bias on `overview()` KPIs and routes while keeping
  the exact JSON response contract consumed by `/monitoring` (`window_secs`, `services`, `kpis`,
  `system`, `engine`, `buckets`, `routes`).

## Tests

- Unit/integration tests in `crates/rizzdb-otel/tests/otel_backend.rs`:
  - Existing `overview()` tests (`external_parent_span_id_is_detected_as_entry_point_root`,
    `filtered_trace_search_matches_overview_route_across_full_scan_window`, end-to-end OTel suite)
    pass unchanged.
  - New parity test comparing SQL-pushed `OtelStore::overview` (both unfiltered and filtered by
    `service`) against an exact in-memory reference computation across multi-service root spans,
    external-parent HTTP spans, DB child spans, errors, and wide latency distributions (`0.1 ms` to
    `2 s`), asserting exact parity on `total_spans`, `total_requests`, `error_requests`, `db_spans`,
    `avg_ms`, `avg_db_ms`, `total_logs`, `error_logs`, `total_metrics`, per-bucket `requests`/`errors`,
    per-route `requests`/`errors`, and bounded quantile accuracy on `p50_ms`/`p95_ms`/`p99_ms`.
- Release Probe D1 (`rizzdb-experiment otel-probe`) verifying `overview` warm p50 `< 8 ms` on 20k
  spans (down from `173.2 ms` baseline).

## Outcome

- Added reproducible Probe D1 benchmark (`rizzdb-experiment otel-probe` in
  `crates/rizzdb-bench/src/otel_probe.rs`).
- Implemented six general engine-wide columnar query optimizations that accelerate SQL `GROUP BY`
  and text-filtered scans for every user:
  - `CompiledExpr::CaseIntBands` binary-search evaluator for monotonic threshold `CASE WHEN`
    histograms plus general infallible 1-branch `eval_case_cond` (`crates/rizzdb-query/src/sql/vec_expr.rs`).
  - Exact 3VL `col != ''` → `col > ''` (and `Bytes`) rewrite for `ValueRange` pushdown
    (`crates/rizzdb-query/src/rewrite.rs`).
  - Zero-allocation `ValueRange` evaluation over stored `Plain`/`Fsst` text bytes with
    `Checked::Full` exact-empty short-circuit (`crates/rizzdb-lsm/src/encoding/select.rs`,
    `crates/rizzdb-lsm/src/colscan/group.rs`).
  - Point-equality-first filter ordering in `ColumnScan` (`crates/rizzdb-lsm/src/colscan/mod.rs`).
  - Zero-allocation 2-key `(Dict, I64)`/`(I64, Dict)` typed hash grouping in `Aggregator` with
    4096-slot dense-pair cap (`crates/rizzdb-query/src/aggregate.rs`, `crates/rizzdb-query/src/kernels.rs`).
- Pushed `OtelStore::overview`, `OtelStore::query_metrics`, and error-filtered `OtelStore::list_traces`
  to pre-prepared columnar SQL rollups (`crates/rizzdb-otel/src/store.rs`) and amended `ADR-0047`.
- **Probe D1 results** (plain release, `testing: off`, 2-vCPU VM, 20k spans + 20k logs + 40k metrics,
  warm p50 / 25 reps):
  - `overview`: `173.2 ms` (audit) / `83.022 ms` (Probe D1 before) → **`7.299 ms`** (**11.4×** faster
    than Probe D1 baseline, **23.7×** faster than audit, meeting E1 `< 8 ms`).
  - `error_traces`: `90.544 ms` → **`6.683 ms`** (**13.5×** faster).
  - `metrics_rollup`: `68.508 ms` → **`4.945 ms`** (**13.9×** faster).
  - `trace_by_id`: `0.202 ms`; `logs_search`: `2.833 ms`.
- Added parity and unit tests (`sql_pushed_overview_and_metrics_match_exact_reference`,
  `case_int_bands_matches_general_case_and_handles_nulls`, `ne_empty_rewrites_to_gt_empty`,
  `select_text_range_equals_decode_then_filter`).

