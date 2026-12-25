---
id: MS-0047
title: "By-construction memory accounting via Rust 1.100 Allocator API, bounded brakes, and drift oracles"
status: done
created: 2026-12-24
activated: 2026-12-25
closed: 2026-12-25
---

# MS-0047 — By-construction memory accounting via Rust 1.100 Allocator API, bounded brakes, and drift oracles

## Goal

Move RizzDB's unified [`MemoryManager`](../../../crates/rizzdb-core/src/memory.rs) (`ADR-0088`)
from voluntary best-effort accounting to **by-construction memory enforcement** across every
$O(N)$ subsystem, eliminating unbounded blind spots without chasing per-byte overhead on small
$O(1)$ / $O(\text{schema})$ allocations ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)):

- **Close live accounting and default-wiring gaps (`IS-eq89`):** fix `ColumnVec::Array` counting
  as `0 B` (and `Int128` at 8 B) in `columns_bytes`, enforce exhaustive `match` in byte estimators,
  wire `QueryMemoryPool::from_manager` by default in `Database::with_engine`, align
  `Server::start` / `DEFAULT_QUERY_MEMORY_LIMIT`, keep `MemoryShares` sums `<= total_budget` when
  `query_memory_limit` is overridden, and bound `read_blob_metered` with `reserve_hard`.
- **Rust 1.100.1 per-collection `Allocator` integration (`IS-xmnm`, `IS-s8mr`):** upgrade the
  workspace toolchain (`rust-toolchain.toml` to `1.100.1`, `rust-version = "1.100"` in `Cargo.toml`
  and `experimental/Cargo.toml`), add one audited `unsafe impl Allocator` module in `rizzdb-core`
  (`memory/alloc.rs`: `AccountingAlloc`, private `BoundedAlloc`, and generic `CountingAlloc<A>`),
  expose safe fallible-only `TrackedBuf` and `TrackedVec<T>` wrappers (so OOM returns `Result` /
  triggers spill and never aborts via infallible `Vec::push`), and migrate large flat buffers across
  `BlockCache`, `BoundedDecodeSink`, `read_blob`, `ReadOnlyOverlayVfs`, WAL/flush/compaction/spill,
  `pgwire`, and `rizzdb-exec` blocking operators while removing `Option<MemoryManager>` /
  `Option<MemorySlot>` from production constructors.
- **Brakes for every memory class (`IS-cprc`):** add `MemoryGuard::try_grow` and lock-free
  `MemoryManager::register_consumer(class) -> ConsumerGuard` (`fair_budget()`), drive `TxnSpill`
  from shared-share `try_grow` + `fair_budget`, scale `MaintenanceRecovery` chunk/cluster sizing
  to concurrent consumers, and rename unconditional `reserve_tracked` to `reserve_mandatory`.
- **Third-party allocating crates (`IS-qzbw`, `IS-p090`):** keep `roaring` and `rustls` as
  upstream dependencies wrapped in `CountingAlloc`-calibrated RAII guards (container-aware heap
  model + pre-deserialization header reservation for `roaring`; per-connection calibrated constant
  for `rustls`), and replace `serde_json::Value` DOM parsing in `rizzdb-core` (`json.rs` +
  `value.rs`) with a pure-Rust zero-copy streaming extractor (`O(depth)` heap) and
  `TrackedVec`-backed flat tape verified against `serde_json` via a differential oracle and fuzz
  target.
- **Static enforcement, Drift Oracle, and per-query allocation telemetry (`IS-dncb`, `IS-knzh`):**
  enforce rules in `cargo xtask check-disallowed` (requiring `Tracked*`/`Accounting*` or
  `// mem-bounded: <reason>` on data-path struct collection fields, forbidding `_ =>` wildcards in
  `*_bytes` estimators, forbidding non-test `MemoryManager::unlimited` / `QueryMemoryPool::new` /
  unaudited `reserve_mandatory`, and restricting `unsafe` to the audited allocator module), backed
  by an exhaustive `DataType` × workload `N`-vs-`4N` Drift Coverage Oracle (`CountingAlloc` vs.
  `MemoryManager`), tightened `ADR-0085` + `K = 16` multi-client concurrency pressure tests,
  `rizzdb-server` `rizzdb_memory_untracked_bytes` metric / soft admission guard, and thread-local
  `QueryAllocScope` per-query real allocation telemetry surfaced in `EXPLAIN ANALYZE` and server
  diagnostics.

## Exit criteria

1. **All 8 issues closed & ADRs finalized (`IS-eq89`, `IS-xmnm`, `IS-cprc`, `IS-s8mr`, `IS-qzbw`,
   `IS-p090`, `IS-dncb`, `IS-knzh`):** workspace runs on Rust `1.100.1` (`rust-version = "1.100"`
   in `Cargo.toml` and `experimental/Cargo.toml`), `ADR-0113` is `accepted`, `ADR-0028` is amended
   for `crates/rizzdb-core/src/memory/alloc.rs`, and `serde_json` is removed from `rizzdb-core`
   production dependencies.
2. **Exhaustive `N`-vs-`4N` Drift Coverage Oracle passes (`IS-knzh`):** under `CountingAlloc`,
   every `DataType` variant (compile-time exhaustive match, explicitly covering `Array`, `Json`,
   `Bytes`, `Text`, `Int128`, `Decimal`) × core `O(N)` paths (full scan + `ResultSet`,
   `ORDER BY` / `GROUP BY` / hash join, `BlockCache`, large `Txn` write-set, `COPY`, `read_blob`,
   `pgwire` portal, default `Database::create()`) satisfies `delta_tracked >= 0.75 * delta_actual`
   (`delta = 4N - N`) and returns both `MemoryManager` and `CountingAlloc` to baseline after drop
   (zero leak).
3. **Calibrated third-party wrappers & zero-DOM JSON parity (`IS-qzbw`, `IS-p090`):**
   - `TrackedRoaring` (calibrated across sparse-array, run, and dense-bitmap shapes, plus
     header-validated pre-deserialization reservation) and `TrackedTlsConn` (calibrated
     `(live(400) - live(100)) / 300`) track within `[0.80x, 1.35x]` of actual live heap under
     `CountingAlloc`.
   - Pure-Rust streaming + `TrackedVec` flat-tape JSON achieves 100% RFC 8259 differential parity
     against `serde_json` (property oracle + fuzz smoke) and uses `O(depth)` transient heap on
     path/scalar extraction (no DOM tree).
4. **Bounded concurrent load & server per-query/drift telemetry (`IS-cprc`, `IS-knzh`):**
   - Extended `ADR-0085` resource oracle (adding `ARRAY`/`JSON`/`BYTES` fixtures) passes under
     `CountingAlloc` with tightened heap cap `<= 4x` query pool (down from `6x` baseline), and a
     concurrent `K = 16` client/txn pressure suite passes under a tight shared `memory_budget`
     with zero OOM aborts and zero counter drift (including Loom schedules).
   - `rizzdb-server` over `pgwire`/HTTP exposes `rizzdb_memory_untracked_bytes` (and unified
     `MemoryManager` metrics) on `GET /metrics` and `GET /metrics.json`, enforces a tested soft
     admission ceiling, and reports real per-query allocation stats (`QueryAllocScope`: total
     allocated bytes, alloc count, peak live bytes) in `EXPLAIN ANALYZE` verified over `pgwire`.
5. **Static enforcement active on every push (`IS-dncb`):** `cargo xtask check-disallowed` enforces
   (a) `Tracked*`/`Accounting*` or `// mem-bounded: <reason>` on data-path struct collection fields
   across `rizzdb-{exec,lsm,txn,store,index,server}`, (b) zero `_ =>` wildcards in `*_bytes` /
   `approx_bytes` estimators, (c) zero non-test `MemoryManager::unlimited`,
   `QueryMemoryPool::new`, or unaudited `reserve_mandatory` calls, and (d) `unsafe` restricted
   solely to the audited allocator module(s) (`ADR-0028`).
6. **Zero correctness, performance, or readiness regressions:**
   - Interleaved release A/B (`scripts/bench-smoke.py` across `oltp-embedded`, `fts-probe`,
     `eshop-analytics`, `rizzdb-sqlbench` `items` + `dml`, with `--callgrind` for `< 50 µs`
     queries) against baseline `9caa426`: `<= 10%` regression on every standing metric, zero
     `explain_*` plan regressions, and 100% row-digest parity.
   - Full `.github/workflows/nightly.yml` green on the milestone-closing commit (all jobs,
     including `ltm-oracle`, `full` + `loom`/`shuttle`, `sanitizers-asan`/`tsan`, `miri`,
     `differentials`, `pg-compat`, `pg-drivers`, `orm-compat`, `blackbox`, `fuzz-smoke`).
   - All 13/13 core subsystems remain `Readiness >= 7.0`, `cargo xtask health` `before -> after`
     delta (baseline `9caa426`) is recorded in `## Retrospective`, and
     [`docs/project/readiness-rubric.md`](../../project/readiness-rubric.md) is updated.

## Protocol

- Execute the 8 issues sequentially in one continuous run: `IS-eq89` -> `IS-xmnm` -> `IS-cprc` ->
  `IS-s8mr` -> `IS-qzbw` -> `IS-p090` -> `IS-dncb` -> `IS-knzh`, committing and pushing each
  directly to `main` gated by `scripts/check-closeout.py --pre-push && git push origin HEAD:main`
  and watching CI in the background via `scripts/watch-ci.py`.
- Run a fresh-agent concurrency/safety review on issues touching `unsafe`, lock-free atomics, or
  concurrent memory budgets (`IS-xmnm`, `IS-cprc`, `IS-s8mr`, `IS-knzh`).
- Verify server- and SQL-visible criteria (`pgwire` frame/COPY metering, `TrackedTlsConn`,
  `rizzdb_memory_untracked_bytes` on `/metrics` and `/metrics.json`, soft admission ceiling,
  `EXPLAIN ANALYZE` per-query allocation stats, and default `query_memory_limit` reconciliation)
  against `rizzdb-server` over `pgwire`/HTTP.
- Measure release A/B performance against baseline `9caa426` using `scripts/bench-smoke.py`
  (interleaved rounds on one host, `--callgrind` for sub-50 µs queries, or GCE `bench.yml`
  `engine-ab` within standing spend limits).
- At milestone closeout, run `cargo xtask health`, `--pre-nightly`, `--differentials`, and hosted
  `nightly.yml` on the closing commit, record `before -> after` structural deltas and updated BARS
  scores in `docs/project/readiness-rubric.md`, move `MS-0047` to `in-review`, and wait for user
  sign-off.

## Scope

- **In scope:** `rizzdb-core` (`memory`, `query_memory`, `json`, `value`), `rizzdb-log`,
  `rizzdb-lsm`, `rizzdb-store`, `rizzdb-index`, `rizzdb-txn`, `rizzdb-exec`, `rizzdb-query`,
  `rizzdb`, `rizzdb-server`, `rizzdb-bench`, `tools/xtask`, workspace Rust `1.100.1` upgrade
  (including `experimental/Cargo.toml`), and `rizzdb-demo-shop` caller updates for `Json` removal
  of `serde_json`.
- **Out of scope:** Static `musl` Linux builds and production global allocator benchmarking
  (`mimalloc`/`jemalloc` -> `MS-0048`), parallel morsel execution (`MS-0010`), native vectors
  (`MS-0043`), and replication/format freeze (`MS-0025`).

## References

- **Apache DataFusion (`refs/datafusion/`):**
  - `refs/datafusion/datafusion/execution/src/memory_pool/mod.rs` & `pool.rs` (`MemoryReservation`,
    `GreedyMemoryPool`, `FairSpillPool`, `TrackConsumersPool` — highlights the per-reservation vs.
    per-consumer cap pitfall and idle-spiller hoarding trap).
  - `refs/datafusion/datafusion/execution/src/memory_pool/merge_memory_pool.rs` (`retain`,
    `WorkspaceLoan`, `ReleaseHold` handoffs without spill thrash).
  - `refs/datafusion/datafusion/execution/src/memory_pool/drift.rs` & `peak_recording.rs`
    (`MemoryDriftTracker`: `allocated - reserved` via cheap atomic `CountingAlloc`, periodic
    `sample()`).
  - `refs/datafusion/datafusion/common/src/utils/proxy.rs` (`VecAllocExt` capacity accounting and
    non-recursive limitation).
- **DuckDB (`refs/duckdb/`):**
  - `refs/duckdb/src/include/duckdb/storage/buffer/buffer_pool.hpp` &
    `refs/duckdb/src/storage/buffer/buffer_pool.cpp` (sharded per-CPU `MemoryUsage`, boundary flush
    on `TryReserveMemory`).
  - `refs/duckdb/src/include/duckdb/storage/temporary_memory_manager.hpp` &
    `refs/duckdb/src/storage/temporary_memory_manager.cpp` (90% ceiling and reserved minimum slots
    for concurrent arriving operators).
- **ClickHouse (`refs/clickhouse/`):**
  - `refs/clickhouse/src/Common/MemoryTracker.h`, `MemoryTracker.cpp`, `CurrentMemoryTracker.cpp`,
    `MemoryTrackerBlockerInThread.h`, `OvercommitTracker.h`, `AllocationInterceptors.cpp`
    (thread-local `untracked_memory` batching, `PauseScope`/blocker across shared caches, and why
    hard enforcement inside `GlobalAlloc` causes re-entrancy and unwind-abort hazards).
  - `refs/clickhouse/src/Common/MemoryWorker.cpp` (drift/re-baselining must compare against live
    allocated bytes, never OS RSS, because dirty-page retention pins RSS near peak).
- **`roaring-rs` (`refs/roaring-rs/`):**
  - `refs/roaring-rs/roaring/src/bitmap/mod.rs`, `container.rs`, `serialization.rs`,
    `statistics.rs`, and `store/{mod.rs,array_store/mod.rs,bitmap_store.rs,interval_store.rs}`
    (sparse Array/Run containers amplify 5–6x after deserialization and up to 8–10x after
    incremental inserts vs. `serialized_size()`, plus 2x transient Run decode spikes and
    header-driven pre-allocation — motivating container-aware `TrackedRoaring` and header
    pre-reservation).
- **RocksDB & Pebble (`refs/rocksdb/`, `refs/pebble/`):**
  - `refs/rocksdb/cache/cache_reservation_manager.{h,cc}` &
    `refs/rocksdb/include/rocksdb/write_buffer_manager.h` (7/8 trigger, 3/4 delayed-decrease
    hysteresis, in-flight flush awareness, atomic rollback).
  - `refs/pebble/internal/cache/cache.go` & `refs/pebble/docs/memory.md` (direct shard reservation
    and strict drop/leak invariants).
- **PostgreSQL & SQLite JSON (`refs/postgres/`, `refs/sqlite/`):**
  - `refs/postgres/src/common/jsonapi.c` & `refs/postgres/src/backend/utils/adt/jsonfuncs.c`
    (zero-DOM streaming RFC 8259 lexer and path extractor in `O(depth)` scratch memory).
  - `refs/sqlite/src/json.c` (compact flat-tape/binary JSON representation avoiding per-node DOM
    heap amplification).

## Outcome

1. **All 8 issues closed & ADRs finalized — MET:**
   - All 8 issues closed sequentially on `main`: `IS-eq89` (`d3f2a34`), `IS-xmnm` (`9e9cbe3`),
     `IS-cprc` (`6b4e8cb`), `IS-s8mr` (`0a6fa1d`), `IS-qzbw` (`1ff2784`), `IS-p090` (`630cbc5`),
     `IS-dncb` (`f510092`), `IS-knzh` (`64214a8`, nightly closeout fixes `9394ca0`).
   - Workspace upgraded to Rust `1.100.1` (`rust-version = "1.100"` in `Cargo.toml` and
     `experimental/Cargo.toml`), `ADR-0113` is `accepted`, `ADR-0028` is amended for
     `crates/rizzdb-core/src/memory/alloc.rs`, and `serde_json` is removed from `rizzdb-core`
     production dependencies (0 production deps).
2. **Exhaustive `N`-vs-`4N` Drift Coverage Oracle passes — MET:**
   - `crates/rizzdb-bench/tests/drift_oracle.rs` and `crates/rizzdb-server/tests/alloc_telemetry.rs`
     verify every `DataType` variant (17-entry compile-time exhaustive match) × Row/Column scans
     (`1.029x` / `1.110x`), isolated `O(1)`-output `ORDER BY` (`1.065x`), `GROUP BY` (`1.927x`),
     `Hash Join` (`1.027x`), all 17 individual types (`0.994x–2.408x`), `BlockCache` warmup
     (`0.975x`), `Txn` write-set (`0.826x`), bulk insert `WriteBuffer` (`0.888x`), all 4
     `BlobKind`s (`1.000x`, with zero-copy `1x` peak on `Bytes`/`Array`), `COPY FROM STDIN`
     (`6.877x`), and suspended `pgwire` portals (`1.008x`) — all `>= 0.75x` with zero leak on drop
     under both default and `RIZZDB_LSM_TINY=1`.
3. **Calibrated third-party wrappers & zero-DOM JSON parity — MET:**
   - `TrackedRoaring` (`crates/rizzdb-index/tests/roaring_calibration.rs`: `0.831x–1.235x` across
     16 sparse/run/dense/mixed shapes + header-validated pre-reservation) and `TrackedTlsConn`
     (`crates/rizzdb-server/tests/tls_calibration.rs`: `7,680 B`, `1.015x`) both track within
     `[0.80x, 1.35x]`.
   - Pure-Rust streaming + `TrackedVec` flat-tape JSON (`crates/rizzdb-core/src/json/`) achieves
     100% RFC 8259 differential parity against `serde_json` (property oracle + fuzz smoke) with
     `O(depth)` path extraction and delivered a `-57.9%` to `-61.5%` speedup on `sql_json_agg`.
4. **Bounded concurrent load & server per-query/drift telemetry — MET:**
   - Extended `ADR-0085` resource oracle (`crates/rizzdb-bench/tests/resource/main.rs`) with
     `fat_rich` (`BYTEA`/`JSON`/`TEXT[]`) and `array_agg` passes all 400 `release-checked` cases
     at tightened `CAP_MULTIPLE = 4` (max peak `14,349 KiB < 32 MiB`, down from `6x`), plus
     `pinned_wide_rows_smoke` passes on every push.
   - `K = 16` concurrent client/txn suites (`drift_oracle` + `alloc_telemetry`) pass under a tight
     `1 MiB` shared budget with real `MemoryBudgetExceeded` / SQLSTATE `53200` rejections, zero
     OOM aborts, and `0 B` drift, backed by 7/7 Loom concurrency models in `rizzdb-core`.
   - `rizzdb-server` exposes `rizzdb_memory_untracked_bytes`,
     `rizzdb_memory_process_allocated_bytes`, and `rizzdb_memory_soft_limit_bytes` on `GET /metrics`
     and `GET /metrics.json`, evicts `BlockCache` and rejects with SQLSTATE `53200` under
     `--soft-memory-limit-mb` / `--soft-memory-limit-bytes`, and reports real per-query
     `QueryAllocScope` stats (`alloc_bytes`, `alloc_count`, `peak_live_bytes`, `tracked_peak_bytes`)
     in `EXPLAIN ANALYZE` verified over real TCP `pgwire`.
5. **Static enforcement active on every push — MET:**
   - `cargo xtask check-disallowed` (`tools/xtask/src/lint/memory_rules.rs`) runs on every push and
     enforces struct collection fields (`Tracked*`/`Accounting*` or `// mem-bounded:` across 196
     files, 7/7 fixtures), zero `_ =>` in `*_bytes`/`approx_bytes` (49 files, 2/2 fixtures), zero
     non-test `MemoryManager::unlimited` / `QueryMemoryPool::new` / unaudited `reserve_mandatory`
     (296 files, 5/5 fixtures), and `unsafe` confined solely to `crates/rizzdb-core/src/memory/alloc.rs`
     (555 files).
6. **Zero correctness, performance, or readiness regressions — MET:**
   - Interleaved release A/B (`scripts/bench-smoke.py --scale full --rounds 3` + `--calibrate-noise`
     + `--callgrind` on fast SQL queries) against baseline `9caa426`: zero `explain_*` plan
     changes, 100% row-digest parity, `<= 10%` regression on every standing metric (`callgrind`
     deterministic instructions: `sql_pk_point` `+3.3%`, `sql_pk_range_100` `+0.4%`,
     `sql_pk_in_50` `+1.8%`, `sql_fts_bm25_top20` `+0.4%`, `sql_ix_in_rows` `+0.4%`,
     `sql_json_attr_filter` `+0.2%`, `sql_join_pk_lookup` `-1.0%`; wall-clock `sql_json_agg`
     `-57.9%` to `-61.5%`, `oltp/4a` `+0.2%`, `fts_*` `-16.5%` to `+5.2%`).
   - Full `.github/workflows/nightly.yml` green (`16/16` jobs: `sim`, `miri`, `ltm-oracle`,
     `build-artifacts`, `sanitizers-asan`, `fuzz-smoke`, `sanitizers-tsan`, `differentials`,
     `pg-compat`, `storage-column`, `real-fs-crash`, `lsm-tiny`, `orm-compat`, `pg-drivers`,
     `full`, `blackbox`) on closing code commit `9394ca0` (run `51819433095`).
   - All 13/13 core subsystems remain `Readiness >= 7.5` (`>= 7.0`), structural delta recorded
     below, and [`docs/project/readiness-rubric.md`](../../project/readiness-rubric.md) updated.

## Retrospective

### Structural Health Delta (`cargo xtask health`: baseline `9caa426` -> `9394ca0`)

| Subsystem | Prod LOC (before -> after) | `Det-Struct` (before -> after) | Delta | Oracle gaps |
| --- | :---: | :---: | :---: | :---: |
| `sync` | 868 -> 868 | 8.4 -> 8.4 | 0.0 | 0 |
| `log` | 15,886 -> 15,887 | 7.3 -> 7.3 | 0.0 | 0 |
| `storage` | 36,227 -> 36,570 | 6.6 -> 6.6 | 0.0 | 0 |
| `index-fmt` | 15,688 -> 15,837 | 4.2 -> 4.3 | +0.1 | 0 |
| `core` | 17,350 -> 20,631 | 5.7 -> 5.9 | +0.2 | 0 |
| `txn-core` | 30,781 -> 30,989 | 5.0 -> 4.9 | -0.1 | 0 |
| `seg-orch` | 10,931 -> 10,934 | 6.2 -> 6.2 | 0.0 | 0 |
| `sql` | 14,547 -> 14,547 | 3.9 -> 3.9 | 0.0 | 0 |
| `exec-core` | 30,220 -> 30,450 | 3.8 -> 3.9 | +0.1 | 0 |
| `exec-subq` | 6,517 -> 6,513 | 8.0 -> 8.0 | 0.0 | 0 |
| `query` | 13,082 -> 13,121 | 6.7 -> 6.7 | 0.0 | 0 |
| `wire-copy` | 4,264 -> 4,319 | 4.2 -> 4.2 | 0.0 | 0 |
| `server-ops` | 8,136 -> 8,318 | 7.2 -> 7.2 | 0.0 | 0 |

### What Worked & What the Oracles Caught

- **Runtime Drift Oracle + 4× Resource Oracle paid off immediately:** they exposed four real
  production blind spots that static checks alone could not see: (1) unmetered `Vec<Vec<Value>>`
  materialization in `QueryRows` (`0.074x -> 0.994x`), (2) `2x` transient overlap in
  `read_blob_metered` (fixed with zero-copy `1x` `Arc<[u8]>` reads for `Bytes`/`Array` and
  explicit overlap reservation for `Text`/`Json`, `0.500x -> 1.000x`), (3) redundant `String`
  allocation in `Json::parse` on already-canonical inputs (`3N -> 2N`), and (4) an unmetered
  `parse(sql)` bypass in `execute_sql_with` (`DeepExpressions` case 208 peak `42.55 MiB -> 9.26 MiB`).
- **Fresh-agent concurrency/safety reviews** on `IS-xmnm`, `IS-cprc`, `IS-s8mr`, and `IS-knzh`
  caught subtle issues before push (TLS aliasing guard ordering, lock-free `BoundedAlloc::try_claim`
  with `catch_unwind`, `soft_reclaim_pressure` wiring into `cache_target()`, and `Account::exceeded`
  budget latching).
- **Zero-DOM flat-tape JSON (`IS-p090`)** removed `serde_json` from `rizzdb-core` (0 prod deps)
  while speeding up `sql_json_agg` by ~2.5×.
- **Process friction logged (`docs/project/suggestions.md`, 4 open entries for triage):**
  cold `--pre-push` 600s cap (`IS-xmnm`), `deploy-demo.yml` startup connect race (`IS-s8mr`),
  nightly round-trip for `slow_`/`RIZZDB_LSM_TINY=1` tests (`IS-knzh`), and `verify-pg-compat.py`
  rotating-seed `AVG(DECIMAL)` scale check (`IS-knzh`, already fixed).


