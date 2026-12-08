---
id: ISS-0p4g
title: "System resources and enriched Storage Engine Health in Monitoring UI"
status: done
priority: P1
milestone: MS-0017
depends: []
adrs: [ADR-0047]
created: 2026-12-08
closed: 2026-12-08
---

# ISS-0p4g — System resources and enriched Storage Engine Health in Monitoring UI

## Goal

The Monitoring UI's `RizzDB Storage Engine Health` card currently renders only 6 raw point-in-time counters (`cache_hit_pct`, `cache_bytes`, `wal_appended_bytes`, `wal_retained_bytes`, `lsm_flushes / lsm_compactions`, `active_pins / gc_passes`) without capacities/limits, warning signals, or host/container resource utilization (CPU, memory, disk, file descriptors). Meanwhile, `DatabaseMetrics` already tracks query memory pool, LSM stalls, block cache evictions, Bloom filters, MVCC retention budgets, and zone-map scan pruning, and `rizzdb-demo-shop` separately reads `/proc/self/status` + cgroup memory only for `/api/memory`.

When this issue closes:
- `EngineMetrics` / `DatabaseMetrics` (and Prometheus `/metrics` + JSON) also expose deterministic capacity/usage denominators (`block_cache.capacity_bytes`, `lsm.memtable_bytes`, `lsm.write_buffer_bytes`, `lsm.max_open_runs`).
- `rizzdb-otel` collects container-aware system resources (CPU % vs. cgroup/vCPU quota, memory used/peak/free/limit with cgroup v2/v1 + host fallback, filesystem free/total via `statvfs`, DB directory size breakdown by data/WAL/index files, uptime, threads, open FDs vs. limit, plus a bounded in-memory sample ring buffer for live sparklines) with zero new external dependencies and clean `null` fallback outside Linux/without `data_dir` (documented via an amendment to `ADR-0047`).
- `/api/otel/overview` returns both `system` and the enriched `engine` payload (including deterministic `status` / `status_reasons`), keeping all existing fields backwards-compatible.
- `MonitoringApp.tsx` renders a Cloud SQL-inspired `System Resources` section (CPU, Memory with stacked engine breakdown bar, Disk & DB Footprint, Instance & Limits, plus live CPU/Memory sparklines) and an enriched `RizzDB Storage Engine Health` card with capacity bars and status badges, verified via unit/integration tests and a headless Playwright visual walkthrough.

## Outcome

- **Engine & Database metrics (`rizzdb-txn`, `rizzdb`):** Added `BlockCacheMetrics::capacity_bytes` and `LsmStats::{memtable_bytes, write_buffer_bytes, max_open_runs}`, exposed in `DatabaseMetrics::to_prometheus()` and `DatabaseMetrics::to_json()`, and covered in `crates/rizzdb/tests/session_and_metrics.rs`.
- **Container-aware system collector (`rizzdb-otel`, `ADR-0047` amendment):** Added `crates/rizzdb-otel/src/system.rs` (`SystemCollector`, `SystemSnapshot`, `SystemHistoryPoint`) reading Linux `/proc/self/*`, `/proc/meminfo`, cgroup v2/v1 CPU & memory limits, and `rustix::fs::statvfs` + 5 s-cached DB directory file breakdown (`.run`/`.tbl`, WAL, `.idx`/`.fts`, other) with zero new external crates and clean `None` fallbacks outside Linux / without `data_dir`. Added a bounded 120-point in-memory live history ring buffer for CPU/memory sparklines without idle DB writes.
- **Overview API & Demo wiring (`rizzdb-otel`, `rizzdb-demo-shop`):** Enriched `/api/otel/overview` with `system` and full `engine` health fields (block cache capacity/evictions/Bloom skip, query memory pool, secondary index heap/scans, LSM memtables/open runs/stalls/write amp, WAL durability lag, MVCC RW/RO pins & retention budget, zone-map skip rate) plus deterministic `engine.status` (`healthy`/`warning`/`degraded`) and `status_reasons`. Wired `data_dir` and `open_ms` from `rizzdb-demo-shop` (`ShopApp::new_with_otel_config`) and standalone `rizzdb-otel`, and added `rizzdb.query_memory.used_bytes`, `rizzdb.lsm.stalls`, and `system.{cpu,memory}.utilization` to `LocalTelemetrySink` OTLP metrics.
- **Monitoring UI (`web/`):** Added the Cloud SQL-inspired `System & Instance Resources` card (CPU with sparkline, Memory with sparkline + stacked engine breakdown bar, Disk & DB Footprint, Process & FDs) and redesigned `RizzDB Storage Engine Health` into 6 structured tiles with capacity progress bars and live status badges. Rebuilt embedded assets via `(cd web && npm run check)` and visually verified desktop (`1440×900`) and mobile (`390×844`) views in headless Chrome via Playwright with 0 console/page errors (catching and fixing a cold-start false-positive cache-hit warning when `evictions == 0`).
- **Verification:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `cargo doc --workspace --no-deps` (default & `--all-features`), `scripts/records.py check`, `cargo nextest run --workspace --profile ci` (1,523 passed), `cargo test --doc --workspace`, `scripts/check-bench-plain.py`, per-crate `cargo check`, and loom tests.
