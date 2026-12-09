---
id: MS-0016
title: "Observability OTel rollups, ingest and time-series compression"
status: done
created: 2026-12-07
closed: 2026-12-09
---

# MS-0016 — Observability OTel rollups, ingest and time-series compression

## Goal

Bring `rizzdb-otel` analytical rollups, OTLP ingest throughput, and time-series/log storage density
into ClickHouse/DuckDB/VictoriaMetrics territory while keeping zero new C dependencies (`ADR-0050`)
([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)):

- **SQL-pushed OTel overview rollups** (`ISS-0143`), replacing the 50,000-row client-side scan in
  `OtelStore::overview` (`173.2 ms` vs DuckDB `2.2 ms` → `<8 ms`, 20–50× speedup).
- **Batched OTLP ingest & adaptive WAL footprint** (`ISS-0144`), reducing per-row insert overhead
  over HTTP JSON and avoiding oversized preallocated WAL segments on small observability/event
  stores.
- **Delta-of-delta timestamp and Gorilla/XOR metric compression** (`ISS-0145`), inspired by
  `refs/victoriametrics/lib/encoding/nearest_delta2.go` and `float.go`, cutting OTel non-WAL disk
  footprint from ~`138 B/rec` to `<50 B/rec` in pure zero-dependency Rust.

## Exit criteria

- **E1 — SQL-pushed OTel `overview()` rollup (`ISS-0143`):** `OtelStore::overview` pushes summary
  KPIs, per-service/per-route rollups, error counts, and 30 time-bucket rollups into columnar SQL
  `GROUP BY` queries (with bounded quantile histogram/sampling for p50/p95/p99), cutting Probe D1
  `overview` warm p50 from `173.2 ms` to **`<8 ms`** on 20k spans while matching exact totals,
  error counts, service/route counts, and bucket sums.
- **E2 — Batched OTLP ingest & adaptive WAL sizing (`ISS-0144`):** OTLP traces/logs/metrics ingest
  uses batched multi-row engine inserts (avoiding per-row SQL prepare/dispatch overhead) with
  optional group/async durability mode for telemetry streams, increasing Probe D1 OTLP JSON ingest
  throughput by **`≥2×`** (`≥35k / ≥45k / ≥60k rec/s` for spans / logs / metrics), and small
  embedded/OTel/event stores size initial WAL segments adaptively so a fresh `<5 MiB` database keeps
  WAL footprint **`≤4 MiB`** (down from `20–32 MiB`).
- **E3 — Delta-of-delta timestamps & XOR float column encoding (`ISS-0145`):** `rizzdb-lsm` column
  storage adds pure-Rust `Encoding::Delta2` (for `I64` / `Timestamp` columns) and
  `Encoding::FloatXor` (Gorilla/Chimp XOR with optional LZ4 block framing, zero new C dependencies
  per `ADR-0050`), cutting Probe D1 80k-record non-WAL OTel storage density from `138 B/rec` to
  **`<50 B/rec`** with full round-trip, bit-flip corruption, and differential column-scan parity
  tests.
- **E4 — Live `rizzdb-demo-shop` `/monitoring` verification:** All `rizzdb-otel` and
  `rizzdb-demo-shop` tests pass and `/api/otel/overview`, OTLP dogfooding ingest, and disk footprint
  are verified on a release build.

## Protocol

- **Probe D1 reproducible OTel harness (`rizzdb-experiment otel-probe`, plain release build):**
  20,000 spans + 20,000 logs + 40,000 metrics (`80,000` records total) ingested via `OtelStore`
  OTLP/HTTP JSON batches on column-primary tables with full indexes + checkpoint. Measure:
  - Ingest throughput (`rec/s` for spans, logs, metrics)
  - Disk footprint: total bytes, WAL bytes, and non-WAL `B/rec`
  - Warm p50 latency (25 repeats) for `overview`, `error_traces`, `trace_by_id`, `logs_search`,
    and `metrics_rollup`
  - Small-store WAL test: fresh `<1k`-record OTel DB WAL bytes after checkpoint/open.
- Compare before/after and against the DuckDB / ClickHouse Probe D1 baselines in
  [perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md).

## Outcome

All exit criteria (`E1`–`E4`) met across `ISS-0143`, `ISS-0144`, and `ISS-0145` with zero new C
or external dependencies (`ADR-0050`):

| Metric (Probe D1, 80k recs, plain release) | Perf Audit Baseline | Target | Achieved | Change |
|---|---:|---:|---:|---:|
| `overview` warm p50 | `173.2 ms` (`83.0 ms` pre-MS-0016) | `< 8 ms` | **`7.315 ms`** | **23.7× faster** |
| `error_traces` warm p50 | `90.5 ms` | — | **`6.964 ms`** | **13.0× faster** |
| `metrics_rollup` warm p50 | `68.5 ms` | — | **`6.775 ms`** | **10.1× faster** |
| `ingest` spans | `15.3k rec/s` | `≥ 35k rec/s` | **`54,166 rec/s`** | **3.54× faster** |
| `ingest` logs | `20.6k rec/s` | `≥ 45k rec/s` | **`49,969 rec/s`** | **2.43× faster** |
| `ingest` metrics | `25.8k rec/s` | `≥ 60k rec/s` | **`87,648 rec/s`** | **3.40× faster** |
| `non_wal` storage density | `138 B/rec` (`75.1 B/rec` post-FSST) | `< 50 B/rec` | **`46.6 B/rec` (`3.56 MiB`)** | **2.96× smaller** |
| `small_db_wal` (default 16 MiB cfg) | `32.00 MiB` | `≤ 4 MiB` | **`2.00 MiB`** | **16.0× smaller** |
| Total disk (80k recs + WAL) | `42.6 MiB` | — | **`5.56 MiB`** | **7.66× smaller** |

- **E4 live `rizzdb-demo-shop` release verification (`--scale small`):** `24/24` `rizzdb-otel` +
  `rizzdb-demo-shop` tests passed; live release server answered `/api/otel/overview` in `4.11 ms`
  warm (`6.52 ms` cold) with `51` traced requests (`162` spans, `111` DB spans, `51` logs, `502`
  metrics, `engine.status = healthy`) and `3.41 MiB` total DB footprint (`wal = 2.00 MiB`,
  `non_wal = 1.41 MiB`).
- **ADRs amended:** `ADR-0014`, `ADR-0018`, `ADR-0034`, `ADR-0047`.

## Retrospective

- **What went well:** Profiling on-disk `.run` sections and exact per-column chunk bytes before
  coding `ISS-0145` immediately revealed that `tree=2`/`tree=3` ordered-index runs (`42.3 B/rec`)
  outweighed the entire column-primary row trees (`25.7 B/rec`), allowing `Delta2` + `FloatXor` +
  Format-4 key/index delta encoding to hit `46.6 B/rec` on the first try with zero external
  dependencies. The fresh `research` WAL durability review caught a subtle stale-spare
  monotonicity edge case before commit, and `scripts/check-closeout.py --pre-push` caught an
  outdated proptest plan assertion right before committing `ISS-0144`.
- **Lesson learned:** `RoaringBitmap::push` calls `BitmapStore::max()`, which scans up to 1024
  `u64` words in reverse on dense containers (>4096 docs); `RoaringBitmap::insert` is O(1) on
  bitmap containers. Always benchmark even "obviously faster" micro-optimizations against Probe
  D1 before keeping them.
- **Follow-up / cooldown check:** Zero open entries in `docs/suggestions.md`; no immediate
  cooldown needed before the next feature milestone.

