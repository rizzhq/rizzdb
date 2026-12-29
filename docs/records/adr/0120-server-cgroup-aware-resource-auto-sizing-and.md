---
id: ADR-0120
title: "Server cgroup-aware resource auto-sizing and Prometheus process/storage metrics"
status: accepted
created: 2026-12-28
issues: [IS-f5ne, IS-gs4r]
---

# ADR-0120 — Server cgroup-aware resource auto-sizing and Prometheus process/storage metrics

## Context

Running `rizzdb-server` in containers (Docker, Kubernetes, Cloud Run/GCE COS) with a hardcoded
256 MiB engine budget and 2 maintenance workers under-utilizes larger pods and risks OOM kills on
smaller containers. Meanwhile, production Prometheus deployments expect every database process to
expose standard `process_*` metrics (especially OS RSS to compare against engine-tracked
`rizzdb_memory_used_bytes` and `rizzdb_memory_process_allocated_bytes`) plus DB-specific `data_dir`
disk usage and volume headroom that `node_exporter` cannot separate into data, WAL, and indexes.
All of this must stay outside the deterministic engine core (`ADR-0011`), require zero new external
dependencies, and keep `/metrics` stateless so multiple scrapers never interfere.

## Decision

1. **Cgroup-aware resource detection & CLI auto-sizing (`rizzdb-server`):**
   - Detect effective memory as `min(host_mem_total, cgroup_memory_limit)` (walking cgroup v2
     ancestors for `memory.max`, or falling back to cgroup v1 `memory.limit_in_bytes` via
     `/proc/self/cgroup` + `/proc/self/mountinfo`) and effective CPUs as
     `min(host_cpus, cgroup_cpu_quota, cpuset_cpus)` (cgroup v2 `cpu.max` / v1 CFS quota).
   - In the `rizzdb-server` CLI binary only (leaving `Server::start` library API deterministic for
     embedded callers and tests): when `--memory-budget-mb` is omitted, auto-size `memory_budget`
     to 60% of effective memory (floor 32 MiB, capped below effective memory on tiny containers);
     when both `--memory-budget-mb` and `--soft-memory-limit-*` are omitted, set
     `soft_memory_limit_bytes` to 80% of effective memory so admission control reclaims caches and
     rejects cleanly (`53200`) ahead of the Linux OOM killer; when `--workers` is omitted, auto-size
     background maintenance workers to `floor(effective_cpus).clamp(1, 4)`. Explicit CLI flags
     always override auto-sizing.
2. **Stateless Prometheus `/metrics` & `/metrics.json` extensions (`rizzdb-server`):**
   - Export standard `process_*` metrics (`process_start_time_seconds`, `process_cpu_seconds_total`,
     `process_cpu_user_seconds_total`, `process_cpu_system_seconds_total`,
     `process_resident_memory_bytes`, `process_resident_memory_peak_bytes`, `process_open_fds`,
     `process_max_fds`, `process_threads`), effective runtime limits (`rizzdb_runtime_cpu_limit`,
     `rizzdb_runtime_memory_limit_bytes`, optional `rizzdb_runtime_cgroup_memory_bytes`, and
     `rizzdb_runtime_info{memory_source=...}`), and 5 s-cached `data_dir` metrics via
     `rustix::fs::statvfs` + directory breakdown (`rizzdb_storage_disk_{total,available}_bytes`,
     `rizzdb_storage_db_{total,data,wal,index,other}_bytes`, `rizzdb_storage_db_files`).
   - Never compute mutable CPU % deltas or store history ring buffers inside `rizzdb-server`;
     consumers (Prometheus `rate()`, or `demo/shop` UI) derive rates from monotonic counters.

## Alternatives considered

- **Delegate all process/disk metrics to `node_exporter` / cAdvisor:** Leaves standalone VM/Docker
  deployments blind, cannot compare OS RSS directly alongside `rizzdb_memory_used_bytes` on one
  endpoint, and cannot attribute disk usage to data vs. WAL vs. indexes.
- **Compute CPU % and keep sparkline history inside `rizzdb-server`:** Breaks stateless Prometheus
  scraping when multiple scrapers poll `/metrics` at different intervals and adds UI-only state to
  the database server.

## Consequences

- `rizzdb-server` scales memory and background workers safely out of the box across 256 MiB–64+ GiB
  containers while preserving explicit flag overrides and deterministic `Server::start` tests.
- Standard Prometheus dashboards and `demo/shop`'s Monitoring UI consume a single `/metrics` scrape.
- Revisit worker auto-sizing when `MS-0010` introduces the shared parallel query worker pool so both
  pools share the same cgroup-aware `effective_cpus` source.

## References

- `refs/tikv/components/tikv_util/src/metrics/process_linux.rs`
- `refs/tikv/components/tikv_util/src/sys/cgroup.rs`
- `refs/tikv/components/tikv_util/src/sys/disk.rs`
- `refs/duckdb/src/common/cgroups.cpp`
- `refs/clickhouse/base/base/cgroupsv2.cpp`

## Amendments

### 2026-12-29, IS-gs4r

Extends `rizzdb-server` runtime telemetry and `soft_memory_limit_bytes` with a proactive
background memory-pressure watchdog (`crates/rizzdb-server/src/pressure.rs`) and non-reclaimable
working-set measurement (`crates/rizzdb-server/src/system.rs`):

1. **Non-reclaimable working-set formula** (matching `refs/clickhouse/src/Common/MemoryWorker.cpp`
   and Kubernetes cAdvisor; never raw `memory.current` or raw `VmRSS` that conflate reclaimable
   kernel page cache):
   - cgroup v2 (only when `MemorySource::Cgroup`): `memory.current - inactive_file` from
     `memory.stat` (fallback: `anon + (kernel - slab_reclaimable)` when `memory.current` or
     `inactive_file` is absent).
   - cgroup v1 (only when `MemorySource::Cgroup`): `memory.usage_in_bytes - total_inactive_file`
     (or `inactive_file`, fallback `total_rss`/`rss`).
   - Non-cgroup Linux hosts (including systemd user slices without a container limit): `RssAnon`
     from `/proc/self/status`.
2. **Three-tier hysteresis + cooldown degradation** over
   `effective_pressure = max(live_allocated_bytes, os_working_set_bytes)` anchored to
   `soft_limit_bytes` (auto-wired from `soft_memory_limit_bytes`, with 5% downward hysteresis on
   every boundary to prevent flapping):
   - **Soft** (`>= 80%` enter / `< 75%` exit): `MemoryManager::reclaim()` +
     `MemoryArbitrator::trim_free_list()` rate-limited by `evict_cooldown` (default 100 ms).
   - **High** (`>= 90%` enter / `< 85%` exit): reject newly admitted non-control queries with
     SQLSTATE `53200` while letting `COMMIT`, `ROLLBACK`, `ROLLBACK TO SAVEPOINT`,
     `RELEASE SAVEPOINT`, `DEALLOCATE`, `DISCARD`, and `CLOSE ALL` proceed so sessions can release
     locks and memory.
   - **Critical** (`>= 100%` enter / `< 95%` exit): cancel the single heaviest active query whose
     live attribution (`max(Statement::charged, QueryAllocStats::live_bytes)`) is at least
     `min_cancel_bytes` (default `clamp(soft_limit / 16, 64 KiB, 1 MiB)`) with typed
     `CancelReason::MemoryPressure` (SQLSTATE `53200`, distinguishing it from `CancelRequest` /
     `statement_timeout` `57014`), rate-limited by `cancel_cooldown` (default 250 ms) so one victim
     unwinds before another is selected and retained glibc arenas over idle/tiny queries cannot
     cause a cancellation death spiral.
3. **Prometheus `/metrics` & `/metrics.json` exports:** `rizzdb_memory_working_set_bytes`,
   `rizzdb_memory_pressure_level` (`0=normal..3=critical`),
   `rizzdb_memory_pressure_evictions_total`, `rizzdb_memory_pressure_rejections_total`, and
   `rizzdb_memory_pressure_cancellations_total`.

