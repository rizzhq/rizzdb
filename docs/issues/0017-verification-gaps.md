---
id: ISS-0017
title: "Verification gaps"
status: in-progress
priority: P2
milestone: MS-0009
depends: [ISS-0043, ISS-0051]
created: 2026-12-03
---

# ISS-0017 — Verification gaps

## Goal

- Multi-writer crash loops (group commit with concurrent writers, `bulk_load`, `CREATE INDEX`,
  and `checkpoint`) and black-box concurrency history checker.
- Extend `tests/model` `Op` enum and crash loops to cover `BulkLoad`, `FtsIndex`,
  `JsonBitmapIndex`, `JsonShredded`, and `CREATE`/`DROP`/`ALTER TABLE` (closing the Stratum-B
  verification gap identified in the 2026-12-09 reviews).
- Fuzzing of WAL, manifest and run decoders (coordinated with `ISS-mgj2`); Miri / sanitizer runs.
- Additional loom models (backup vs. cleanup/close, block cache, real index build, `bulk_gate`,
  registry races).
- Stronger `SimVfs` fault injection (bit rot on synced data, persistent `ENOSPC`, errors on
  create/rename/read/open, and fixing `SimFile::name` across `wal-spare -> wal-` renames so
  `fail_syncs_matching("wal-")` covers spare-rolled WAL segments); self-maintaining crash-loop
  seeds (replace the 6 fragile magic seeds in `crash_loop.rs` — `SEED_LSM`, `PIN_REFERENCE*`,
  `PIN_LSM*`, backup — that shift whenever VFS/engine op counts change with deterministic
  halt-targeting or a built-in `--find-pin` mode in `rizzdb-experiment`).
- From the suggestion box (2026-11-26 to 2026-11-29):
  - ADR-0011 decides a seeded deterministic executor for all simulation concurrency; none
    exists (tests call `Engine::maintain` or step manual executors): build it, or supersede
    that decision.
  - The LSM `stall_timeout` is 60 s of real time, so a seed that halts the device turns a 5 s
    crash test into a 7–9 minute one that still passes (seed 10646864465736333409): a
    simulated clock for it, and a test history that runs long prints its seed.
  - Test hooks so tests run end to end instead of calling internals: a `TestHooks`
    before-attach hook for index builds (an attach overflow, a non-empty attach tail in one
    build instead of up to 100 rebuilds), and a `ReadFaults` armed for one method (a failed
    uniqueness probe alone).
  - A `locks::assert_held` beside `locks::ranked`, so "this runs with X held" is checked where
    a doc says it.
  - Loom models report the number of interleavings explored (`LOOM_LOG` or a counter), so a
    rewiring's effect on coverage is visible; `rizzdb-log` joins the loom command.
  - A variant of `check_bitmap_index_fresh` that compares only the bitmaps of clean rows, so
    the crash loop can check an index after ordinary commits.

## Behavior

1. **Lock-holding invariant assertion (`locks::assert_held`):**
   - `rizzdb_base::locks::assert_held(rank: u8, what: &str)` verifies in debug non-`loom` builds
     that the calling thread currently holds a ranked lock at `rank` in `HELD`, panicking with
     the held stack if not. Documented "caller holds X" engine helpers (`checkpoint_holding_run`,
     `maintain_index`, LSM flush/compaction locked helpers) assert the required rank on entry.
2. **End-to-end test seams (`TestHooks::before_attach`, method-scoped `ReadFaults`, clean-row
   bitmap freshness check, `SimHaltClock`, and slow-seed reporting):**
   - `TestHooks::before_attach: Option<Arc<testing::BeforeAttachHook>>` runs `(RepId, attempt)`
     outside all locks immediately before `handover_attempt` acquires `maintenance_section`,
     allowing end-to-end tests to exercise non-empty attach tails and `attach_overflows` in one
     build without internal `LogBuild` mocks.
   - `ReadFaults` supports arming faults scoped to a single `ReadOp` (`Get`, `GetByKey`,
     `KeyOwner`, `IndexProbe`, `IndexScan`, `KeyScan`, `MultiGet`, `Scan`, `RetainedValues`,
     `WriteCheckpoint`) and optional countdowns (`fail_op` / `fail_op_times`), enabling isolated
     end-to-end uniqueness-probe fault tests.
   - `rizzdb_index::compare_clean_rows_with_fresh` and
     `EngineInner::check_bitmap_index_clean_rows(IndexId)` compare clean rows (`seq ∉ D_p`) for
     exact bitmap and `latest` equality against a fresh build at `visible_ts` while verifying
     every dirty row (`seq ∈ D_p`) retains its live bit at `visible_ts`, consistent `latest`,
     exact row count, and exact bit counters.
   - `SimClock`-backed `SimHaltClock` advances simulated time directly in `Clock::on_wait` once
     `SimVfs::halted()` is reached, eliminating 60 s real-time `stall_timeout` waits on halted
     devices; `rizzdb_seed::for_seeds` prints a `slow seed=...` diagnostic whenever a single
     history exceeds the slow-seed wall-clock threshold (`5 s` default, `RIZZDB_SLOW_SEED_SECS`).
   - Pre-existing seeded worst-point lookahead in
     `persisted_decisions::the_wal_an_attached_representation_holds_stays_bounded` accounts for
     1 KiB WAL segment-header rollovers and coinciding task checkpoints so random `ci` seeds do
     not under-count `worst_keeps`.
3. **Stronger `SimVfs` fault injection & self-maintaining crash-loop pin targeting:**
   - `FileObj` tracks the current directory name across `SimVfs::rename` so open `SimFile` and
     `SimSyncHandle` handles created as `wal-spare` and renamed to `wal-*.log` report their
     post-rename name to `fail_syncs_matching`, `appended_bytes`, and hold logs.
   - `SimVfs` adds deterministic fault injection for:
     - synced-data bit rot (`corrupt_synced_bit` / `fail_bit_rot_reads`),
     - persistent `ENOSPC` (`set_enospc(bool)` / byte quota) failing `create`, `preallocate`, and
       `append` with no partial durable corruption and clean recovery once cleared, and
     - seeded or prefix-targeted errors on `create`, `rename`, `read`/`read_at`, and
       `open`/`open_read`.
   - Replace the 6 fragile op-count-dependent magic seeds in `crash_loop.rs` (`SEED_LSM`,
     `PIN_REFERENCE`, `PIN_REFERENCE_PREALLOCATED`, `PIN_LSM`, `PIN_LSM_PREALLOCATED`, backup
     seed `14`) with deterministic self-maintaining targeting / automatic pin discovery, and add
     `--find-pin` to `rizzdb-experiment crash`.
4. **Extended `tests/model`, multi-writer crash loops, and concurrency history checker:**
   - Extend `rizzdb_model::history` (`HistoryConfig`, `Op`, `OpResult`, `HistoryTarget`, `Model`)
     and `EngineTarget` with opt-in ratios (default `0.0`) covering:
     - `BulkLoad` on newly created tables (and non-empty rejection),
     - `FtsIndex` (`CREATE`/`DROP` full-text index + `fts_search` checked against model
       tokenization),
     - `JsonBitmapIndex` (`CREATE`/`DROP` JSON bitmap index + `json_bitmap_eval` checked against
       model JSON path predicates) and `JsonShredded` column-primary JSON payloads (nested
       objects, arrays, mixed scalar types, schema shifts across row groups and compactions),
     - dynamic `CREATE TABLE`, `DROP TABLE`, `TRUNCATE TABLE`, and `ALTER TABLE` (`ADD`/`RENAME`/
       `DROP COLUMN`).
   - Add multi-writer crash loops exercising concurrent group-commit writers alongside
     `bulk_load`, `CREATE`/`DROP INDEX` (ordered, bitmap, FTS, JSON bitmap), `ALTER TABLE`, and
     `checkpoint`, verifying post-crash recovery, `ShadowValidator`, clean-row bitmap freshness,
     FTS, JSON bitmap, ordered indexes, and row/column data.
   - Add a black-box multi-thread concurrency history checker verifying Snapshot Isolation
     (atomic visibility, monotonic snapshots, first-committer-wins write-conflict exclusion, and
     commit-timestamp serialization order) across concurrent writers, readers, DDL, and aborts.
5. **`loom` expansion, interleaving counters, `SeededExecutor::run_steps`, & `ADR-0011` amendment:**
   - Add a shared `loom` model runner helper that counts explored permutations (`AtomicUsize`),
     asserts non-trivial interleaving exploration (`>= 1`, or multi-branch bounds), and prints
     counts when `LOOM_LOG=1` (or in test output); add `rizzdb-log` `loom_*` tests (WAL
     durability/sync leader coordination) and include `-p rizzdb-log` in `scripts/check-closeout.py`
     and `.github/workflows/nightly.yml`.
   - Add `loom_*` concurrency models for:
     1. online backup file hold vs. file cleanup / engine close,
     2. `BlockCache` concurrent miss/insert/evict/`set_effective_capacity`,
     3. online index `build_step` completion/failure vs. concurrent writer / `drop_index`,
     4. `CommitPipeline::bulk_gate` shared committers vs. exclusive `bulk_load`,
     5. `SnapshotRegistry` pin / exclude / revoke horizon races.
   - Extend `SeededExecutor` with `run_steps(&self, max_steps: u64) -> u64` for bounded seeded
     background interleaving mid-maintenance without draining to idle, and amend `ADR-0011`
     (`ADR-0042` + `ISS-0017`) to record the narrowed `SeededExecutor` design and remove the
     stale `"no seeded deterministic executor exists"` note.
   - Note coordination with `ISS-mgj2` for WAL/manifest/run decoder fuzzing (`fuzz/` +
     deterministic `tests/fast` corpus replay + `nightly.yml` `fuzz-smoke`) and verify pure
     unsafe/core primitives cleanly.

## Tests

- Unit tests (`crates/rizzdb-base`, `crates/rizzdb-log`, `crates/rizzdb-index`, `crates/rizzdb-txn`,
  `tests/seed`, `tests/model`):
  - `locks::assert_held` positive + `#[should_panic]` unheld rank test.
  - `SimVfs` `wal-spare -> wal-*.log` rename updates handle name for `fail_syncs_matching`,
    `appended_bytes`, and `read_at`; synced-data bit rot surfaces `WalCorrupted` /
    `StorageCorrupted`; persistent `ENOSPC` rejects writes/creates without corrupting durable
    state and recovers once cleared; `create`/`rename`/`read_at`/`open` injected errors.
  - `compare_clean_rows_with_fresh` catches corrupted clean-row bitmaps and missing dirty-row
    live bits while accepting unpruned dirty rows after ordinary commits.
  - `SeededExecutor::run_steps` deterministically interleaves bounded steps across seeds.
  - `rizzdb-model` unit/suite history tests exercising `BulkLoad`, `FtsIndex`, `JsonBitmapIndex`,
    `JsonShredded`, and `CREATE`/`DROP`/`TRUNCATE`/`ALTER TABLE`.
- Fast integration tests (`crates/rizzdb-txn/tests/fast/`):
  - `TestHooks::before_attach` exercising non-empty attach tail and `attach_overflows` in one
    real index build.
  - Single-method `ReadFaults` faulting `KeyOwner` uniqueness probe alone while surrounding scans
    and gets succeed.
  - `SimHaltClock` completing halted-device LSM `stall_timeout` (`60 s`) in `< 50 ms` real time.
  - Fast smoke runs (`< 1 s`) of extended model operations (`BulkLoad`, `FtsIndex`,
    `JsonBitmapIndex`, `JsonShredded`, table DDL), multi-writer crash recovery, and the
    black-box Snapshot Isolation concurrency history checker.
- Differential & slow tests (`crates/rizzdb-txn/tests/diff/`, `crates/rizzdb-bench/tests/slow/`):
  - Deep multi-seed differential sweeps with `BulkLoad`, `FtsIndex`, `JsonBitmapIndex`,
    `JsonShredded`, and table DDL across `Reference`, `Lsm`, and `Column` storage (including
    `RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column`).
  - Self-maintaining `crash_loop.rs` (`0` fragile magic seeds) + multi-writer crash loop
    (`concurrent writers + bulk_load + CREATE/DROP INDEX + ALTER TABLE + checkpoint`) + bit-rot /
    `ENOSPC` / read-open fault crash recovery tests.
- `loom` suite (`RUSTFLAGS="--cfg loom -D warnings"` across `rizzdb-log`, `rizzdb-index`,
  `rizzdb-lsm`, `rizzdb-txn`):
  - Existing + 6 new `loom_*` models passing in release mode and reporting explored interleaving
    counts.

