---
id: ISS-0017
title: "Verification gaps"
status: done
priority: P2
milestone: MS-0009
depends: [ISS-0043, ISS-0051]
created: 2026-12-03
adrs: [ADR-0011]
closed: 2026-12-11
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
   - `SimClock`-backed `SimHaltClock` advances simulated time directly in `Clock::before_wait` once
     `SimVfs::halted()` is reached, eliminating 60 s real-time `stall_timeout`, build, settle, and
     index coverage waits on halted devices; `rizzdb_seed::for_seeds` prints a `slow seed=...`
     diagnostic whenever a single history exceeds the slow-seed wall-clock threshold (`5 s`
     default, `RIZZDB_SLOW_SEED_SECS`).
   - Pre-existing seeded worst-point lookahead in
     `persisted_decisions::the_wal_an_attached_representation_holds_stays_bounded` accounts for
     1 KiB WAL segment-header rollovers and coinciding task checkpoints so random `ci` seeds do
     not under-count `worst_keeps`.
3. **Stronger `SimVfs` fault injection & self-maintaining crash-loop pin targeting:**
   - `FileObj` tracks the current directory name across `SimVfs::rename` so open `SimFile` and
     `SimSyncHandle` handles created as `wal-spare` and renamed to `wal-*.log` report their
     post-rename name to `fail_syncs_matching`, `appended_bytes`, and hold logs.
   - `SimVfs` adds deterministic fault injection for:
     - synced-data bit rot (`corrupt_synced_bit` / `corrupt_random_synced_bit`),
     - persistent `ENOSPC` (`set_enospc(bool)` / `set_max_bytes`) failing `create`, `preallocate`,
       and `append` with no partial durable corruption and clean recovery once cleared, and
     - seeded or prefix-targeted errors on `create`, `rename`, `read`/`read_at`, and
       `open`/`open_read`.
   - Replace the 6 fragile op-count-dependent magic seeds in `crash_loop.rs` (`SEED_LSM`,
     `PIN_REFERENCE`, `PIN_REFERENCE_PREALLOCATED`, `PIN_LSM`, `PIN_LSM_PREALLOCATED`, backup
     seed `14`) with deterministic self-maintaining targeting / automatic pin discovery, and add
     `--find-pin` to `rizzdb-experiment crash`.
4. **Extended `tests/model`, multi-writer crash loops, and concurrency history checker:**
   - Extend `rizzdb_model::history` (`HistoryConfig`, `Op`, `OpResult`, `HistoryTarget`, `Model`)
     and `EngineTarget` with opt-in ratios (default `0.0`) covering:
     - `BulkLoad` on newly created or existing tables (exercising both direct-run WAL-bypass
       installs and batched MVCC fallbacks),
     - `FtsIndex` (`CREATE`/`DROP` full-text index + `fts_search` checked against model
       tokenization),
     - `JsonBitmapIndex` (`CREATE`/`DROP` JSON bitmap index + `json_bitmap_eval` checked against
       model JSON path predicates) and `JsonShredded` column-primary JSON payloads (nested
       objects, arrays, mixed scalar types, schema shifts across row groups and compactions),
     - dynamic `CREATE TABLE`, `DROP TABLE`, `TRUNCATE TABLE`, and `ALTER TABLE` (`ADD`/`RENAME`/
       `DROP COLUMN`).
   - Add multi-writer crash loops exercising concurrent group-commit writers alongside
     `bulk_load`, `CREATE`/`DROP INDEX` (ordered, bitmap, FTS, JSON bitmap), `ALTER TABLE`, and
     `checkpoint` with mid-flight `SimVfs::halt_after`, verifying post-crash recovery,
     `ShadowValidator`, clean-row bitmap freshness, FTS, JSON bitmap, ordered indexes, and
     row/column data.
   - Add a black-box multi-thread concurrency history checker verifying Snapshot Isolation
     (atomic visibility, monotonic snapshots, first-committer-wins write-conflict exclusion,
     bounded conflict justification, and commit-timestamp serialization order) across concurrent
     writers, readers, DDL, and aborts.
5. **`loom` expansion, interleaving counters, `SeededExecutor::run_steps`, & `ADR-0011` amendment:**
   - Add a shared `loom` model runner helper that counts explored permutations (`AtomicUsize`),
     asserts non-trivial interleaving exploration (`>= 1`, or multi-branch bounds), and prints
     counts when `LOOM_LOG=1`; add `rizzdb-log` `loom_*` tests (WAL durability/sync leader
     coordination, spare `take_skip`, and `FileHold` + `RetireQueue` vs. `cleanup`) and include
     `-p rizzdb-log` in `scripts/check-closeout.py` and `.github/workflows/nightly.yml`.
   - Add `loom_*` concurrency models for:
     1. online backup file hold vs. file cleanup / engine close,
     2. `BlockCache` concurrent miss/insert/evict/`set_effective_capacity`,
     3. online index `build_step` completion/failure vs. concurrent writer / `drop_index`,
     4. `CommitPipeline::bulk_gate` shared committers vs. exclusive `bulk_load` (modelling the
        real in-flight queue drain between `sequence` and `publish`),
     5. `SnapshotRegistry` pin / exclude / revoke horizon races.
   - Extend `SeededExecutor` with `run_steps(&self, max_steps: u64) -> u64` for bounded seeded
     background interleaving mid-maintenance without draining to idle, and amend `ADR-0011`
     (`ADR-0042` + `ISS-0017`) to record the narrowed `SeededExecutor` design and remove the
     stale `"no seeded deterministic executor exists"` note.
   - Coordinate with `ISS-mgj2` for WAL/manifest/run/index decoder fuzzing (`fuzz/` +
     deterministic `tests/fast` corpus replay + `nightly.yml` `fuzz-smoke`); engine crates forbid
     `unsafe_code` at the workspace lint level (`cargo xtask check-disallowed` confines the sole
     allocator hook to `crates/rizzdb-bench/src/peak.rs`).

## Tests

- Unit tests (`crates/rizzdb-base`, `crates/rizzdb-log`, `crates/rizzdb-index`, `crates/rizzdb-txn`,
  `tests/seed`, `tests/model`):
  - `locks::assert_held` positive + `#[should_panic]` unheld rank test.
  - `SimVfs` `wal-spare -> wal-*.log` rename updates handle name for `fail_syncs_matching`,
    `appended_bytes`, and `read_at`; synced-data bit rot surfaces `WalCorrupted` /
    `CheckpointCorrupted` / `StorageCorrupted`; persistent `ENOSPC` rejects writes/creates without
    corrupting durable state and recovers once cleared; `create`/`rename`/`read_at`/`open`
    injected errors.
  - `compare_clean_rows_with_fresh` catches corrupted clean-row bitmaps and missing dirty-row
    live bits while accepting unpruned dirty rows after ordinary commits.
  - `SeededExecutor::run_steps` deterministically interleaves bounded steps across seeds and
    drives background maintenance in `extended_model_history_smoke`.
  - `rizzdb-model` unit/suite history tests exercising `BulkLoad`, `FtsIndex`, `JsonBitmapIndex`,
    `JsonShredded`, and `CREATE`/`DROP`/`TRUNCATE`/`ALTER TABLE`.
- Fast integration tests (`crates/rizzdb-txn/tests/fast/`):
  - `TestHooks::before_attach` exercising non-empty attach tail and `attach_overflows` in one
    real index build.
  - Single-method `ReadFaults` faulting `KeyOwner` uniqueness probe alone while surrounding scans
    and gets succeed.
  - `SimHaltClock` completing halted-device LSM `stall_timeout` (`60 s`) in `< 50 ms` real time.
  - Fast smoke runs (`< 1 s`) of extended model operations (`BulkLoad`, `FtsIndex`,
    `JsonBitmapIndex`, `JsonShredded`, table DDL), multi-writer crash recovery, post-install
    `bulk_load` WAL-rollover failure consistency, and the black-box Snapshot Isolation concurrency
    history checker.
- Differential & slow tests (`crates/rizzdb-txn/tests/diff/`, `crates/rizzdb-bench/tests/slow/`):
  - Deep multi-seed differential sweeps with `BulkLoad` (both direct-run WAL-bypass and batched
    MVCC paths), `FtsIndex`, `JsonBitmapIndex`, `JsonShredded`, and table DDL across `Reference`,
    `Lsm`, and `Column` storage (including `RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column`).
  - Self-maintaining `crash_loop.rs` (`0` fragile magic seeds) + multi-writer crash loop
    (`concurrent writers + bulk_load + CREATE/DROP INDEX + ALTER TABLE + checkpoint`) + bit-rot /
    `ENOSPC` / read-open fault crash recovery tests.
- `loom` suite (`RUSTFLAGS="--cfg loom -D warnings"` across `rizzdb-log`, `rizzdb-index`,
  `rizzdb-lsm`, `rizzdb-txn`):
  - Existing + new `loom_*` models (`55` total across 4 crates) passing in release mode and
    reporting explored interleaving counts under `LOOM_LOG=1`.

## Outcome

Closed all Stratum-B verification gaps and suggestion-box testing/simulation items for `MS-0009`,
uncovering and fixing real engine defects in `Engine::bulk_load`, `BlockCache`, and `--cfg loom`
builds along the way:

- **Engine defects caught & fixed:**
  1. Direct-run `Engine::bulk_load` (`crates/rizzdb-txn/src/bulk_load.rs`,
     `crates/rizzdb-log/src/{lib.rs, wal.rs}`): previously skipped `next_txn_id` advancement,
     skipped commit-stream `Subscription` publication (`ShadowValidator` and `rizzdb-events` missed
     bulk-loaded rows and observed non-dense `commit_ts` jumps), omitted a poison check under
     `bulk_gate` before `manifest.install_edit`, and left live reads diverging from `MANIFEST-*` if
     creating the next WAL segment failed after manifest installation. Direct-run `bulk_load` now
     checks engine/WAL poison under `bulk_gate`, advances `next_txn_id`, publishes `Record::Commit`
     (`<= 5,000` rows directly; `> 5,000` rows via 5,000-row streaming batches when subscribers are
     active), and always installs the matching in-memory LSM version, conflict horizon, subscriber
     notification, and `visible_ts` once `MANIFEST-*` commits on disk (poisoning the engine for
     subsequent writes if post-install WAL rollover fails).
  2. `BlockCache` (`crates/rizzdb-lsm/src/cache.rs`): `get_entry` and `insert_entry` previously
     loaded `shard_capacity()` *before* locking the shard `Mutex`, allowing a concurrent
     `set_effective_capacity` shrink (`ADR-0014`) to finish while an in-flight insert evicted
     against the stale larger capacity. Fixed by loading `shard_capacity()` (`Ordering::Acquire`)
     under the shard `Mutex` and verified under `loom`.
  3. Pre-existing `--cfg loom` compile & test-filter defects: gated `writer.root()` in
     `crates/rizzdb-txn/src/testing/fuzz.rs`, `LatestValues::for_each_known` in
     `crates/rizzdb-index/src/codes.rs`, and `request_sync_rebuild` in
     `crates/rizzdb-txn/src/handover.rs` with `not(loom)`, and renamed `close_races_commit` /
     `close_races_task_entry` in `crates/rizzdb-txn/src/close_loom.rs` to `loom_*` so the `loom_`
     filter runs them (`55` `loom_*` tests across `rizzdb-log`, `rizzdb-index`, `rizzdb-lsm`, and
     `rizzdb-txn`).
  4. Pre-existing `RIZZDB_LSM_TINY=1` seed-corpus drift in `seed_corpus_lsm_run`
     (`crates/rizzdb-txn/src/testing/fuzz.rs`): pinned `lsm: LsmConfig::standard()` so
     `fuzz_corpus_lsm_run_replay_and_mutations` matches committed `fuzz/corpus/lsm_run/` seeds
     under `RIZZDB_LSM_TINY=1` (`nightly.yml` `lsm-tiny` job), and ensured `RepControl::wait_for`
     (`crates/rizzdb-index/src/rep.rs`) drops `self.changed.0` before calling `Clock::before_wait`
     so `SimClock::on_advance` wake hooks never self-deadlock.
  5. Hosted `nightly.yml` closeout-gate catches: replaced unconditional Linux-only
     `rustix::fs::fadvise` in `StdFile::will_need` (`crates/rizzdb-log/src/vfs.rs`) with
     `rustix::fs::fcntl_rdadvise` (`F_RDADVISE`) on Apple Darwin so `rizzdb-log` and downstream
     crates compile and pass on macOS (`macos-smoke`), and widened the `1.8σ` Bernoulli lower bound
     in `ordered_index_queries_match_the_reference_on_every_storage`
     (`crates/rizzdb-query/tests/diff/differential.rs`) to `> 100` (`> 5.3σ` below mean `~250`).
- **Verification & simulation infrastructure delivered:**
  - `rizzdb_base::locks::assert_held` wired into `checkpoint_holding_run`, `maintain_locked`,
    `maintain_index`, `maybe_shed_dirty_index`, `flush_step_locked`, `freeze_at`,
    `install_memtable_merge`, `installed_locked`, and `install_compaction`.
  - `TestHooks::before_attach`, `ReadOp`-scoped `ReadFaults`, `compare_clean_rows_with_fresh` /
    `check_bitmap_index_clean_rows`, `Clock::before_wait` + `SimHaltClock` (eliminating 60 s
    real-time waits on halted `SimVfs`, including `RIZZDB_SEED=10646864465736333409` in `0.04 s`),
    slow-seed diagnostics (`RIZZDB_SLOW_SEED_SECS`), `SeededExecutor::run_steps`, and append-only
    amendment to `ADR-0011`.
  - `SimVfs` `FileObj::name` tracking across `wal-spare -> wal-*.log` renames, synced-data bit rot,
    persistent `ENOSPC` / `set_max_bytes`, `create`/`rename`/`read`/`open` fault injection,
    pin-free self-maintaining `crash_loop.rs` (`0` fragile magic seeds), and
    `rizzdb-experiment crash --find-pin`.
  - Extended `rizzdb-model` (`BulkLoad`, `FtsIndex`, `JsonBitmapIndex`, `JsonShredded`, dynamic
    `CREATE`/`DROP`/`TRUNCATE`/`ALTER TABLE`), black-box multi-thread Snapshot Isolation
    concurrency history checker (`si_checker.rs`), and mid-flight multi-writer `SimVfs` crash loop
    (`multi_writer_crash_loop`).
  - Shared `loom` permutation-counting runner (`check_builder` / `check_model`), `-p rizzdb-log` in
    closeout and `nightly.yml`, and new `loom_*` models for WAL `SyncPoint` / `take_skip` /
    `FileHold`, `BlockCache`, `CommitPipeline::bulk_gate` (1,138 in-flight interleavings),
    `SnapshotRegistry`, online index build vs. writer/drop, and online backup hold vs.
    cleanup/close.


