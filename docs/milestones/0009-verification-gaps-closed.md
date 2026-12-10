---
id: MS-0009
title: "Verification gaps closed"
status: active
created: 2026-12-03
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

