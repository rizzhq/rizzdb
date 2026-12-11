---
id: MS-0009
title: "Verification gaps closed"
status: done
created: 2026-12-03
closed: 2026-12-11
---

# MS-0009 — Verification gaps closed

## Goal

Build a production-grade verification architecture and CI pipeline immediately after `MS-0019`,
closing every blind spot that allowed Stratum-B defects to reach `main` while keeping local
developer feedback fast:

- Overhaul test tier placement (retire the 114-line hardcoded exclusion list in
  `.config/nextest.toml` via structural `tests/fast`/`tests/suite`/`tests/diff`/`tests/slow`
  organization) and eliminate wall-clock and `lsm-tiny` flakes (`ISS-0072`, `ISS-0080`) so
  `nightly.yml` is reliably 100% green.
- Extend `tests/model`, `loom`, and multi-writer `SimVfs` crash loops to cover `BulkLoad`,
  `FtsIndex`, `JsonBitmap`, `JsonShredded`, and DDL (`CREATE`/`DROP`/`ALTER TABLE`), plus
  `SimVfs` read/open fault injection, `wal-spare` rename fix, sim-clock `stall_timeout`, and
  `locks::assert_held` (`ISS-0017`).
- Add a randomized SQL differential oracle against SQLite with `ALTER TABLE`, `JSON`, `FTS`,
  `Decimal`, CTEs, subqueries, and a strict "never panics" invariant (`ISS-a1d5`).
- Add decoder & wire-protocol fuzzing (SQL, `pgwire`, `rizzdb-http`, `.run`, `.fts`, `.jbm`, WAL,
  manifest) with deterministic CI corpus replay, schedule `crash-campaign.yml`, add `pg-drivers`
  and macOS socket smoke checks to CI, enforce a green `nightly.yml` gate on milestone close, and
  fix benchmark integrity gaps (`ISS-mgj2`).
- Complete remaining storage format/memory caps, backpressure/durability polish, and SQL
  `CHECKPOINT`/`COMPACT` testing statements (`ISS-0043`, `ISS-0051`, `ISS-5we3`).

## Exit criteria

- **E1 (Structural test tiers, zero wall-clock/`lsm-tiny` flakes & fast `--pre-push` — `ISS-0072`, `ISS-0080`):**
  - *Baseline:* `[profile.ci]` in `.config/nextest.toml` carries `114` manual `test(=...)`
    exclusions; warm `scripts/check-closeout.py --pre-push` takes `~104 s`;
    `a_waiters_hold_excludes_its_wait` uses real-time `200 ms` sleeps / `< 50 ms` hold bounds in the
    fast tier; `compact_table_rewrites_flushed_runs_into_larger_row_groups` uses an env-gated
    `3×` vs. `4×` magic ratio under `RIZZDB_LSM_TINY=1`.
  - *Target:* `0` individual `test(=...)` exclusions remain in `[profile.ci]` (all heavy, oracle,
    and exhaustive tests placed structurally in `tests/diff/`, `tests/slow/`, `mod slow`, or
    `slow_*`); fast-tier timing tests use `SimClock` (or run outside the parallel fast tier) and
    pass `200/200` consecutive runs under parallel CPU load; `compact_table` derives its chunk bound
    directly from configured row-group/run limits for both default and `RIZZDB_LSM_TINY=1`; warm
    `scripts/check-closeout.py --pre-push` finishes in **`≤ 75 s`** on a 2-vCPU + `mold` Linux
    devbox (`0` tests `≥ 1.0 s` in `ci`).
- **E2 (Randomized SQL differential oracle, never-panics invariant & SQL `CHECKPOINT`/`COMPACT` — `ISS-5we3`, `ISS-a1d5`):**
  - *Baseline:* SQLite differential coverage consists of `55` static hand-written queries over fixed
    schemas, and SQL has no `CHECKPOINT` or `COMPACT` statements.
  - *Target:* Embedded SQL and `pgwire` support permission-gated `CHECKPOINT` and
    `COMPACT TABLE <name>` (`ISS-5we3`); a deterministic seed-driven (`rizzdb_seed`) SQL generator
    and differential oracle (`ISS-a1d5`) compares RizzDB (row and column storage, indexed and
    unindexed, across memtable, `CHECKPOINT`, and `COMPACT`) against SQLite and an unoptimized scan
    oracle over `ALTER TABLE ADD/DROP COLUMN`, `JOIN` (inner/left/cross), CTEs, subqueries
    (`IN`/`EXISTS`/scalar), `CASE`/`COALESCE`/`NULLIF`, mixed-scale `Decimal`, `JSON`
    (`u64 > i64::MAX`, `-0.0`, nested objects/arrays), and `FTS`/`bm25()`, checking all output
    values and column/wire types (including empty results and `LIMIT 0`); an adversarial
    ill-typed/deep/malformed SQL generator verifies **0 panics and 0 memory/time budget escapes**
    (`< 1 s` smoke in `tests/fast`, deep sweeps in `tests/diff` and `[profile.differentials]`).
- **E3 (Decoder & wire-protocol fuzzing, scheduled CI campaigns, cross-OS smoke & benchmark integrity — `ISS-mgj2`):**
  - *Baseline:* `0` fuzz targets in tree; `crash-campaign.yml` is manual-only (`0` scheduled runs);
    `nightly.yml` runs on Linux only without fuzz smoke, `pg-drivers`, or macOS socket checks;
    `eshop_crossdb.py` checks cross-DB state agreement only post-seed and `compare.py`/`sqlbench`
    leave RizzDB `QueryMemoryPool` uncapped (`None`).
  - *Target:* Fuzz targets with committed seed corpora replay deterministically in `< 1 s` in
    `tests/fast` and run in a time-bounded fuzz-smoke job in `nightly.yml`, covering SQL
    lexer/parser/binder, `pgwire` framing + Extended Query state machine, `rizzdb-http`, and all
    on-disk decoders (`.run` encodings including `Delta2`/`FloatXor`/`FSST`/`LZ4`/`JsonShredded`,
    `.fts`, `.jbm`, `.idx`, WAL frames, `ManifestV2`) with `0` panics/OOMs; `crash-campaign.yml`
    runs on a schedule; `nightly.yml` includes `pg-drivers` and a `macos-latest` socket/server smoke
    job; `docs/development-process.md` explicitly requires a green `nightly.yml` run on the
    milestone-closing commit; `eshop_crossdb.py` verifies post-workload cross-DB state fingerprints
    and `compare.py`/`sqlbench` enforce `memory_mb` via `QueryMemoryPool`.
- **E4 (Extended `tests/model`, multi-writer crash loops, `SimVfs` fault injection & `loom` coverage — `ISS-0017`):**
  - *Baseline:* `tests/model` and crash loops omit `BulkLoad`, `FtsIndex`, `JsonBitmapIndex`,
    `JsonShredded`, and DDL (`CREATE`/`DROP`/`ALTER TABLE`); `crash_loop.rs` relies on `6` fragile
    magic seeds; LSM `stall_timeout` waits `60 s` of real wall time; `SimFile::name` does not update
    across `wal-spare -> wal-` rename; `loom` covers 3 crates (`47` tests) without `rizzdb-log` or
    interleaving counts.
  - *Target:* `tests/model` and crash loops cover `BulkLoad`, `FtsIndex`, `JsonBitmapIndex`,
    `JsonShredded`, and `CREATE`/`DROP`/`ALTER TABLE`, plus multi-writer crash loops (concurrent
    group commit + `bulk_load` + `CREATE INDEX` + `checkpoint`) and black-box concurrency history
    checking; `SimVfs` injects synced-data bit rot, persistent `ENOSPC`, and
    create/rename/read/open faults with `wal-spare -> wal-` rename tracking and self-maintaining pin
    targeting (`0` fragile magic seeds); LSM `stall_timeout` uses `SimClock`; `TestHooks`
    before-attach, single-method `ReadFaults`, clean-row `check_bitmap_index_fresh`, and
    `locks::assert_held` are wired; `loom` includes `rizzdb-log` and new models (backup vs.
    close/cleanup, block cache, index build, `bulk_gate`, registry) reporting interleaving counts;
    `ADR-0011`'s deterministic simulation executor decision is implemented or explicitly amended.
- **E5 (Storage format/memory caps & backpressure/durability polish — `ISS-0043`, `ISS-0051`):**
  - *Baseline:* Manifest snapshots lack a hard `64 MiB` cap and WAL replay buffers whole segments;
    bitmap value codes, per-row-group bytes, and conflict-table/index-root/key-log memory are not
    all bounded/charged under `memory_budget`; L0 backpressure jumps straight to `WriteStalled`,
    failed ordered-index builds lack durable failure state, and long snapshots lack bounded
    GC/dirty-set handling.
  - *Target:* Hard `64 MiB` manifest snapshot cap, streaming WAL replay, per-row-group byte cap,
    bitmap value-code cap/reclamation, and `memory_budget` accounting for conflict tables, index
    roots, and key logs (`ISS-0043`), plus L0 slowdown stage before `WriteStalled`, durable failure
    state for failed ordered-index builds, and bounded long-snapshot GC/dirty-set handling
    (`ISS-0051`), each covered by deterministic `SimVfs` unit/fast tests.

## Protocol

- **Order of work:**
  1. Fast, deterministic loop & SQL test primitives first: `ISS-0072` + `ISS-0080` (structural test
     tiers, `≤ 75 s` `--pre-push`, zero fast-tier/`lsm-tiny` flakes) and `ISS-5we3` (SQL
     `CHECKPOINT` and `COMPACT TABLE`).
  2. Core `P1` verification suites: `ISS-a1d5` (randomized SQL differential + never-panics oracle)
     and `ISS-mgj2` (decoder/protocol fuzzing, scheduled `crash-campaign.yml`, `macos-latest` +
     `pg-drivers` in `nightly.yml`, benchmark integrity).
  3. Storage caps, backpressure, and deep simulation: `ISS-0043` and `ISS-0051`, followed by
     `ISS-0017` (extended `tests/model`, multi-writer crash loops, `SimVfs` fault injection, and
     new `loom` models exercising the final caps and backpressure rules).
  4. Any real data-safety, correctness, or resource-bound engine defect uncovered by the new
     oracles, fuzzers, or crash loops is fixed immediately with a deterministic regression test (or
     filed at `P0`).
- **Measurements & verification gates:**
  - Warm `scripts/check-closeout.py --pre-push`: median of 3 consecutive warm runs on the 2-vCPU
    Linux devbox with `mold`, checking `target/nextest/ci/junit.xml` (`0` tests `≥ 1.0 s`).
  - Flake-fix rule (`ISS-0072`): `200` consecutive runs under parallel CPU load (`0` failures).
  - Milestone closeout gate (`scripts/records.py milestone review MS-0009`): 100% green hosted
    `ci.yml`, full expanded `nightly.yml` (`full`, `lsm-tiny`, `differentials`, `storage-column`,
    fuzz smoke, `pg-drivers`, `macos-latest` smoke), and 300-run `crash-campaign.yml` on the
    closing commit.

## Scope

In: `ISS-0072`, `ISS-0080`, `ISS-5we3`, `ISS-a1d5`, `ISS-mgj2`, `ISS-0043`, `ISS-0051`, `ISS-0017`.
Out: Multi-core OLAP parallelism, multi-way join reordering/spilling, partitions, and replication
(`MS-0010`), and new index families / extension framework (`MS-0011`).

## Outcome

All five exit criteria (`E1`–`E5`) met across `8/8` delivered issues (`ISS-0072`, `ISS-0080`,
`ISS-5we3`, `ISS-a1d5`, `ISS-mgj2`, `ISS-0043`, `ISS-0051`, `ISS-0017`), with zero cuts:

- **E1 (Structural test tiers, zero wall-clock/`lsm-tiny` flakes & fast `--pre-push`) — MET:**
  - `ISS-0072`: Retired all `114` hardcoded `test(=...)` exclusions from `[profile.ci]` in
    `.config/nextest.toml` (`0` individual test exclusions remain) via structural `tests/fast`,
    `tests/suite`, `tests/diff`, `tests/slow`, `mod slow`, and `slow_*` placement; moved wall-clock
    hold timing to `SimClock` (`200/200` consecutive parallel runs passing).
  - `ISS-0080`: Derived `compact_table`'s chunk bound directly from `LsmConfig` row-group and run
    limits so both default and `RIZZDB_LSM_TINY=1` configurations test the exact physical bound.
  - Warm `scripts/check-closeout.py --pre-push` on the 2-vCPU + `mold` Linux devbox completed 3
    consecutive warm runs in `72.3 s`, `69.8 s`, and `68.9 s` (median **`69.8 s` ≤ `75 s`**).
- **E2 (Randomized SQL differential oracle, never-panics invariant & SQL `CHECKPOINT`/`COMPACT`) — MET:**
  - `ISS-5we3`: Added SQL `CHECKPOINT` and `COMPACT [TABLE] <name>` (`ADR-0054`) across `rizzdb-sql`,
    `rizzdb-query`, `rizzdb`, and `rizzdb-server` (permission-gated via `--allow-maintenance-sql`,
    rejecting execution inside explicit transactions).
  - `ISS-a1d5`: Built a deterministic seed-driven (`rizzdb_seed`) SQL generator & differential
    oracle against SQLite and `ScanOnlyReader` across row/column storage, secondary indexes,
    `ALTER TABLE`, joins, CTEs, subqueries, `CASE`/`COALESCE`/`NULLIF`, mixed-scale `Decimal`,
    `JSON` (`u64 > i64::MAX`, `-0.0`, nested paths), and `FTS`/`bm25()`, plus an adversarial
    ill-typed/deep/malformed SQL fuzzer (`0` panics / budget escapes) — uncovering and fixing real
    mixed-scale `Decimal` coercion and empty-result/`LIMIT 0` wire-type bugs.
- **E3 (Decoder & wire-protocol fuzzing, scheduled CI campaigns, cross-OS smoke & benchmark integrity) — MET:**
  - `ISS-mgj2`: Added 9 `fuzz/` targets (`sql_frontend`, `pgwire_protocol`, `http_request`,
    `lsm_run`, `fts_decoder`, `jbm_decoder`, `idx_decoder`, `wal_decoder`, `manifest_decoder`) with
    committed `fuzz/corpus/` seed replay in `tests/fast` (`< 1 s`) and `--profile release-checked`
    `fuzz-smoke` in `nightly.yml` (`scripts/fuzz-smoke.py`); scheduled `crash-campaign.yml`; added
    `pg-drivers` and `macos-latest` socket/VFS smoke jobs to `nightly.yml` (which immediately
    caught an unguarded Linux-only `rustix::fs::fadvise` in `StdFile::will_need`, fixed with Darwin
    `fcntl_rdadvise`, plus a `1.8σ` `ordered_plans > 200` flake in `rizzdb-query` widened to
    `> 100`); enforced post-workload cross-DB state fingerprints in `eshop_crossdb.py` and
    `QueryMemoryPool` caps in `compare.py`/`rizzdb-sqlbench`.
- **E4 (Extended `tests/model`, multi-writer crash loops, `SimVfs` fault injection & `loom` coverage) — MET:**
  - `ISS-0017`: Extended `rizzdb-model` and differential/crash suites to `BulkLoad` (both direct-run
    WAL-bypass and batched MVCC paths), `FtsIndex`, `JsonBitmapIndex`, `JsonShredded`, and dynamic
    `CREATE`/`DROP`/`TRUNCATE`/`ALTER TABLE`; added black-box multi-thread Snapshot Isolation
    history verification (`si_checker.rs`) and mid-flight multi-writer `SimVfs` crash loops; added
    `SimVfs` synced-data bit rot, persistent `ENOSPC`, `create`/`rename`/`read`/`open` fault
    injection, `wal-spare -> wal-*.log` post-rename handle tracking, self-maintaining crash-loop
    targeting (`0` fragile magic seeds), and `rizzdb-experiment crash --find-pin`; wired
    `locks::assert_held`, `TestHooks::before_attach`, `ReadOp`-scoped `ReadFaults`,
    `compare_clean_rows_with_fresh`, `Clock::before_wait` + `SimHaltClock`, slow-seed diagnostics,
    and `SeededExecutor::run_steps` (`ADR-0011` amended); expanded `loom` across 4 crates (`55`
    permutation-counted `loom_*` models including `rizzdb-log`) — uncovering and fixing real engine
    bugs in direct-run `Engine::bulk_load` (commit-stream publication, `next_txn_id` advancement,
    poison gating, and post-install WAL rollover consistency) and `BlockCache` (concurrent
    `set_effective_capacity` shrink race).
- **E5 (Storage format/memory caps & backpressure/durability polish) — MET:**
  - `ISS-0043`: Enforced hard `64 MiB` manifest snapshot cap (`ADR-0036` amended), 64 KiB streaming
    WAL replay, `max_group_bytes` per-row-group split cap (`ADR-0034` amended), `max_index_codes`
    bitmap value-code cap + zero-ref reclamation, and unified `memory_budget` accounting across
    conflict tables, bitmap index roots, and key logs (`ADR-0014` amended).
  - `ISS-0051`: Added proportional L0 `l0_slowdown` commit pacing before `l0_stop` (`ADR-0014`
    amended), durable `CatalogChange::IndexFailed` persistence across restarts and recovery
    (`ADR-0030` amended), and insert-only `dirty_bytes` retention revocation + bounded dirty-set
    shedding (`max_index_dirty_bytes`, `ADR-0017` amended).
- **ADRs created / amended:** Created `ADR-0054`; amended `ADR-0011`, `ADR-0014`, `ADR-0017`,
  `ADR-0030`, `ADR-0034`, `ADR-0036`.
- **Hosted closeout gates (`2b14dcc`):** 100% green across all push workflows (`CI` `48696806192`,
  `Deploy demo` `48697142518`, `PG Drivers E2E` `48696806239`, `Records` `48696806110`), 300-run
  `crash-campaign.yml` (`48696808957`, `7m 46s`), and 7/7 `nightly.yml` (`48696805066`: `full`
  `21m 02s`, `lsm-tiny` `17m 27s`, `storage-column` `20m 36s`, `differentials` `4m 55s`,
  `fuzz-smoke` `3m 33s`, `pg-drivers` `1m 10s`, `macos-smoke` `1m 12s`).

## Retrospective

- **What went well:** Ordering `ISS-0072` + `ISS-0080` + `ISS-5we3` first gave every subsequent
  verification and storage issue a sub-75 s warm `--pre-push` loop and first-class SQL
  `CHECKPOINT`/`COMPACT` primitives. Building the new verification suites immediately paid for
  themselves by catching real engine bugs in production code before any user hit them: mixed-scale
  `Decimal` expression coercion and `LIMIT 0` wire types (`ISS-a1d5`), direct-run `Engine::bulk_load`
  skipping `Subscription` publication / `next_txn_id` / post-install WAL-rollover synchronization
  (`ISS-0017`), `BlockCache` shard-capacity shrink races (`ISS-0017`), and pre-existing `--cfg loom`
  and `RIZZDB_LSM_TINY=1` seed-corpus defects (`ISS-0017`).
- **What caused friction:** On 2-vCPU cloud devboxes, `check-closeout.py` warm/cold classification
  still misfires after root-crate edits (`ISS-a1d5`), real-disk `StdVfs` `fsync` tests occasionally
  cross the 1.0 s fast-tier warning threshold under parallel I/O (`ISS-0043`), and full uncapped
  debug `cargo nextest run --workspace` (~18–20 min on 2 vCPUs) exceeds the cloud harness's 600 s
  single-command cap (`ISS-0017`), making `--fast` locally + hosted 4-vCPU `nightly.yml` the right
  division of labor.


