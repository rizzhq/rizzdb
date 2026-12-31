# ADR-0011 — Deterministic I/O seam and simulation testing

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0038](0038-vfs-directory-lock-and-export.md), [ADR-0042](0042-maintenance-driver.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0101](0101-read-only-offline-verify-via-copy-on-write-vfs.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md), [ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0012](0012-catalog-ddl-and-manifest.md)

## Context

Recovery bugs show up only under specific crash points and partial writes. Real-process
crash testing is slow and not reproducible. The README asks for crash injection before and
after log flush, publication, checkpoint and compaction, and every failure must be
reproducible.

## Decision

### Vfs

- All file I/O goes through a `Vfs` trait (open, create, read, append, fsync, rename, delete,
  directory fsync, list). No file-truncate primitive is needed: torn WAL tails are never truncated in place
  ([ADR-0002](0002-logical-only-wal.md)). Production uses `StdVfs`.
- `SimVfs` keeps files in memory and models durability like a conservative POSIX filesystem:
  - file contents are durable only after fsync of that file,
  - **create, delete and rename** of a directory entry are durable only after fsync of the
    directory,
  - on a simulated crash it keeps a random, seed-determined subset of non-durable changes,
    including torn writes at 512-byte sector granularity and zero-filled tails.
- `SimVfs` can inject `write` and `fsync` errors.

### Scheduling

- All concurrency in simulation tests runs on a seeded deterministic executor, through an
  `Executor` trait:
  - background work (compaction, index builds, checkpoints, commit-stream consumers),
  - **the test's transaction drivers**.
- Real OS threads are used only in `loom` tests and in separate non-deterministic stress tests.
- All randomness in tests comes from a seed, printed on failure and overridable with
  `RIZZDB_SEED`.
- `loom` is used for the commit-section, publication and snapshot-registry core ([ADR-0003](0003-single-commit-sequencer.md),
  [ADR-0006](0006-snapshot-registry-and-gc-horizon.md)), where real atomics and locks are involved.

## Alternatives considered

- **Kill-the-process tests on a real filesystem:** realistic, but slow, non-deterministic and
  dependent on the filesystem. Can be added later as a smoke test.
- **Fail points (`fail` crate) only:** injects errors but does not model lost unsynced data.

## Consequences

- Engine code must not call `std::fs` or spawn threads directly; the only exception is the
  `ThreadExecutor` in `rizzdb-txn`. Reviews check this, and a
  clippy `disallowed_methods` lint enforces it.
- Engine code that blocks (locks, waiting on a queue) must be usable from the deterministic
  executor, with explicit mapping rules for blocking operations.
- `SimVfs` is a meaningful amount of code. It is built minimally and extended only
  as new storage capabilities require it.

## Amendments

### 2026-11-01

- The experiment binary `rizzdb-experiment` (crate `rizzdb-bench`) may spawn threads. It is a test
  harness, not engine code; its crate-level `allow` names this amendment.

### 2026-11-26

Changes from the initial decision:

- **Differs from the code, with no later decision:** there is no seeded deterministic executor that runs all simulation concurrency. Deterministic tests use no executor and call `Engine::maintain`, or step hand-written manual executors; `ThreadExecutor` is the only `Executor` in engine code.
- The `Vfs` has grown: `read_at`, `sync_data`, `random_u64` ([ADR-0018](0018-wal-v2-manifest-v2-and-io.md)), `create_preallocated`, and `lock`, `exists`, `export`, `local_dir` ([ADR-0038](0038-vfs-directory-lock-and-export.md)).
- Still holds: `StdVfs` and `SimVfs`, 512-byte sectors, injected write and sync failures, `RIZZDB_SEED`, the disallowed-methods list.

### 2026-11-26

`Vfs::local_dir` is removed with the vestiges of the cut hard-link export, and `Vfs::export`
returns the bytes copied ([ADR-0038](0038-vfs-directory-lock-and-export.md)).

### 2026-12-07

`VfsReadFile` adds `supports_parallel_reads(&self) -> bool` (default `false`) and
`read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>>` (default sequential loop over
`read_at`). `StdVfs`'s Unix read handle (`StdFile`) returns `true` and backs multi-range
`read_many` calls with a lazy, bounded process-wide OS `pread` worker pool (16 threads, caller
participates so batches cannot deadlock), keeping `rizzdb-lsm` and all higher engine crates
thread-free and `loom`-clean while `SimVfs` remains strictly sequential and deterministic.
Wrappers (`ReadAheadFile`, `CheckedReadFile`) forward both methods.

### 2026-12-08

`VfsReadFile` adds `read_many_files(&self, requests: &[(Arc<dyn VfsReadFile>, u64, usize)]) -> Result<Vec<Vec<u8>>>` (default sequential loop over `file.read_at(offset, len)`). `StdFile` executes multi-request batches across one or more handles on the same lazy bounded `ReadPool`, allowing `rizzdb-lsm` to batch cold entry-block and column-chunk reads across multiple disjoint runs in one parallel wave while remaining thread-free and `loom`-clean. Wrappers (`ReadAheadFile`, `CheckedReadFile`) forward `read_many_files`.

### 2026-12-10

- **Deterministic background executor ([ADR-0042](0042-maintenance-driver.md) decision 7, closed):** `rizzdb-txn` provides
  `SeededExecutor` (behind `feature = "testing"`), which schedules background maintenance tasks on
  the calling thread in pseudo-random order drawn from `RIZZDB_SEED` via both
  `SeededExecutor::run_until_idle()` (tick + drain) and `SeededExecutor::run_steps(max_steps)`
  (bounded mid-job interleaving without forcing parked `Idle` tasks ready). Transaction drivers
  remain sequential on the test thread, multi-threaded on OS threads in multi-writer crash and
  concurrency history tests, or exhaustively scheduled under `loom`.
- **Stronger `SimVfs` fault injection & post-rename tracking:** `SimVfs` tracks each open handle's
  latest directory name across `rename` (so `wal-spare -> wal-*.log` rollovers match `wal-` sync
  faults and byte counters) and supports deterministic synced-data bit rot, persistent `ENOSPC`,
  and create/rename/read/open error injection.
- **Simulated halt clock & `loom` expansion:** `Clock::before_wait` and `SimHaltClock` advance
  simulated time immediately once `SimVfs::halted()` is reached so halted-device LSM
  `stall_timeout` (`60 s`) completes without real-time sleep; `rizzdb_seed::for_seeds` reports slow
  seeds exceeding `RIZZDB_SLOW_SEED_SECS` (`5 s` default); `rizzdb-log` joins the `loom` suite and
  `loom` models report explored interleaving counts.

### 2026-12-11

- **Full-engine deterministic PCT scheduling (`--cfg shuttle`):** `rizzdb-base::sync` adds a
  `#[cfg(all(shuttle, not(loom)))]` backend alongside `loom`, plus `EngineMutex` / `EngineCondvar`
  aliases (`std::sync` in normal and `--cfg loom` builds; `shuttle::sync` under `--cfg shuttle`)
  covering engine-level locks (`CommitSection`, `priority_gate`, `manifest`, `gc`,
  `checkpoint_run`, `LsmAuthority` mutexes, `FullStateDurability`, and `SimVfs`). Per-fiber
  `shuttle::thread_local!` preserves `SECTION`, `ROLLOVER`, and debug lock-rank (`HELD`) checks
  during Shuttle runs.
- **Role vs. `loom`:** `loom` stays the exhaustive weak-memory-ordering verifier for extracted
  atomic/lock protocols; `shuttle` runs deterministic PCT schedules (`rizzdb_base::sync::check_pct`,
  reproducible via `RIZZDB_SEED`) directly over the unmodified production `EngineInner` + `SimVfs`
  (`Maintenance::Manual`) to catch cross-subsystem races (MVCC FCW + two-horizon GC, direct
  `bulk_load`, online `backup`, `DROP INDEX` vs. compaction, and `Engine::close`) without manual
  test hooks or sleeps. `shuttle` is strictly gated under `[target.'cfg(shuttle)'.dependencies]`
  so production builds carry zero extra dependencies ([ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md)).
- **CI integration:** Runs as `RUSTFLAGS="--cfg shuttle -D warnings" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib shuttle_` in `nightly.yml` and full `scripts/check-closeout.py`.

### 2026-12-15

The seeded deterministic executor of the decision exists, under `--cfg shuttle` (feature
`testing`): `SimExecutor` in `rizzdb-txn`.

- **One schedule:** every background task it is given (`Maintenance::Executor`) and every
  test driver (`SimExecutor::spawn_driver`, plus the test body) is a shuttle fiber; shuttle's
  seeded random scheduler picks the next fiber at every synchronization point.
  `SimExecutor::run(SimConfig::new(seed), body)` runs one execution, so the seed decides the
  whole interleaving and `RIZZDB_SEED` reproduces it; a failing run prints the exact command.
- **Time:** the engine's clock is the executor's `SimClock` (`SimExecutor::clock`), moved only
  by a clock fiber that the scheduler (`QuiescentScheduler`) runs when no other fiber can run.
  It moves time to the earliest pending timer: a task's `wake_at`, its fallback tick (as the
  worker pool's), a driver's `SimExecutor::sleep`, or the end of a bounded engine wait
  announced through `Clock::before_wait`; the clock's `on_advance` hooks wake the engine's
  waits. No timer pending while every fiber waits is reported as a deadlock, and simulated time
  past `SimConfig::time_limit` as a liveness failure, both with the seed.
- **Blocking contract:** engine code that blocks does so on `rizzdb_sync::sync` primitives
  (`EngineMutex`, `EngineCondvar`, the std/loom/shuttle switch), which yield to the schedule
  under `--cfg shuttle`. The representation maintenance mutexes, the ordered-index build jobs,
  the forced-query coverage wait (`RepControl`) and the result hand-off of `run_parallel` and of
  parallel group encoding (a one-shot slot replacing `std::sync::mpsc`) moved to them. A raw
  `std::sync` lock remains only as a leaf held for a check or a copy, with no synchronization
  point inside it.
- **Still on OS threads, and why:** the production `WorkerPool` and `StdVfs`'s read pool (the
  simulation replaces both: `SimExecutor` and `SimVfs`); `loom` models (weak memory orderings
  of extracted protocols); the PCT `shuttle_` scenarios that spawn shuttle threads directly
  (small races checked exhaustively per schedule depth); and the non-deterministic stress and
  crash binaries.
- **Seeded histories:** `shuttle_sim_bank_history_reproduces_and_holds_its_oracles` runs
  several drivers of transfers, account churn, audits, foreground checkpoints and GC and disk
  images, with an ordered and a bitmap index built online, over LSM storage with tiny limits
  and all background tasks on the executor; every snapshot keeps the bank's total, every read
  and the final state equal the commit-order replay, each image recovers to a prefix holding
  every commit acknowledged before it, and the same seed gives the same fingerprint.
  `SeededExecutor` stays for tests that step tasks between foreground operations on one
  thread.

### 2026-12-19

- **Simulated network seam (`SimNetwork`):** `crates/rizzdb-txn/src/executor/sim.rs` adds
  `SimNodeId`, `SimPacket`, and `SimNetwork` driven solely by `SimExecutor`'s clock and RNG
  (unidirectional partitions, healing, probabilistic packet drop, and bounded delivery jitter),
  giving future replication protocols a deterministic transport seam without adding
  any OS sockets or threads.
- **Whole-engine deterministic simulator (`rizzdb-experiment sim`):** `crates/rizzdb-bench/src/sim.rs`
  (gated under `feature = "verify"`) drives the full `Engine` (`RowStorage::Lsm` and
  `RowStorage::Column`, out-of-row `.blb` blobs + GC, ordered/bitmap/JSON/FTS indexes, chunked
  transactions, row locks, online backup, clean reopen, and crash/restart) under swarm-style
  per-seed feature and `SimVfs` fault mixes (`fail_writes`, `fail_syncs`, `ENOSPC`, torn-write
  crashes, bit-rot detection probes), validating snapshot reads, range scans, and commits against
  `rizzdb-model`, asserting post-fault liveness, and minimizing any failure via delta-debugging
  into a compact operation log plus a one-line `RIZZDB_SEED=` reproducer.
- **CI cadence & Shuttle expansion:** `rizzdb-txn` adds targeted `shuttle_` concurrency models for
  blob GC vs. snapshots, chunked txns + row locks, run-metadata cache eviction, and a whole-engine
  `SimExecutor` swarm + liveness scenario; `nightly.yml` runs `>= 1M` simulator ops per night and
  `.github/workflows/sim-weekly.yml` runs `>= 10M` ops weekly across advancing seed windows.

### 2026-12-19

- **Real-filesystem validation (`scripts/real-fs-crash.py`, `nightly.yml` `real-fs-crash`):**
  Validates `SimVfs`'s conservative POSIX durability model against a real `rizzdb-server` process
  running over `StdVfs` on real filesystems (`--mode kill9` with `SIGKILL`, and `--mode lazyfs`
  with FUSE LazyFS `lazyfs::clear-cache` dropping unsynced page-cache writes and un-fsynced
  directory entries). Runs `>= 1,000` crash/recovery cycles across row and column storage (with
  out-of-row blobs, periodic checkpoints, and racing in-flight commits), asserting zero lost
  acknowledged commits and clean `VERIFY DATABASE` / `rizzdb-server verify --json`.
- **Post-"fsyncgate" `fsync` error semantics (`crates/rizzdb-txn/tests/fast/real_fs_durability.rs`):**
  Verifies directly on `StdVfs` that a one-shot `EIO` from `fdatasync`/`fsync` during a WAL commit
  returns `Error::CommitOutcomeUnknown`, **never** retries `fsync` on the same descriptor (safe
  against Linux >= 4.13 `PG_dirty` clearing), immediately poisons the engine (`Error::Poisoned` on
  subsequent commits), and recovers cleanly on reopen; also verifies `sync_dir` failure and
  preallocated WAL rollover (`StdVfs::create_preallocated` writes real zero blocks rather than
  sparse `ftruncate`).
- **Audit result:** Zero durability mismatches found between `StdVfs` and `SimVfs`; online
  `verify_no_orphans` was hardened with `Checkpointer::session_first_id()` after the 1,000-cycle
  `kill -9` campaign exposed a race with concurrent background flush file-ID allocation.

### 2026-12-30

- **Per-engine hash seed & deterministic statement nonce:** `EngineInner::from_parts` draws a
  128-bit `hash_seed: (u64, u64)` once from `Vfs::random_u64()` (OS CSPRNG under `StdVfs` and
  `SimVfs::new_ephemeral()`; strictly deterministic under `SimVfs::new(seed)`). Each statement
  derives its own 128-bit seed via domain-separated `sip_hash_13(engine_seed, stmt_nonce)` from a
  monotonic `AtomicU64`, propagating `EngineInner -> Txn -> Statement -> Resources::hash_seed`.
- **Determinism preserved:** Two engines opened on identical `SimVfs::new(seed)` streams observe
  identical engine and per-statement hash seeds, identical hash-table iteration orders, and
  bit-for-bit identical query outputs (`HashJoin`, `GROUP BY`, `PlanCache`), with zero `RandomState`
  or OS entropy in simulation.

### 2026-11-02 — [ADR-0017](0017-conflict-table-and-two-horizons.md)

Adds the injectable monotonic `Clock` seam (`SimClock` in simulation) alongside `Vfs`.

### 2026-12-22 — [ADR-0101](0101-read-only-offline-verify-via-copy-on-write-vfs.md)

Adds `StdVfs::open_read_only` and copy-on-write `ReadOnlyOverlayVfs` so offline verification cannot mutate the backing directory.

### 2026-12-23 — [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)

Backs `StdVfs::random_u64` and `SimVfs::new_ephemeral()` with OS CSPRNG (`getrandom`) and adds descriptor-confined `StdVfs::open_confined_backup_dir`.

### 2026-12-28 — [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)

Enforces static `REGULATED_TRAITS` conformance enrollment and `FORWARDING_WRAPPERS` completeness across `Vfs`/`Clock`/`Executor` implementations.

### 2026-12-29 — [ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)

Adds closure-scoped batched multi-file reads (`VfsReadFile::read_batch_unordered` / `IoBatch`) with deterministic `SimBatchFaults` on `SimVfs`.
