---
id: ADR-0011
title: "Deterministic I/O seam and simulation testing"
status: accepted
created: 2026-10-31
amended-by: [ADR-0017, ADR-0018, ADR-0038, ADR-0042]
issues: [ISS-0017, ISS-zgnp]
---

# ADR-0011 — Deterministic I/O seam and simulation testing

- **Status:** Accepted (2026-10-31, with the Phase 1 spec)
- **Audit (2026-11-26):** Amended by ADR-0018, ADR-0038; the deterministic executor differs from the code. The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Date:** 2026-10-31
- **Phase / spec:** phase-1 (Vfs), phase-2 (scheduler)
- **Related:** ADR-0002, ADR-0003, ADR-0012, README "Correctness and testing strategy"

## Context

Recovery bugs show up only under specific crash points and partial writes. Real-process
crash testing is slow and not reproducible. The README asks for crash injection before and
after log flush, publication, checkpoint and compaction, and every failure must be
reproducible.

## Decision

### Vfs

- All file I/O goes through a `Vfs` trait (open, create, read, append, fsync, rename, delete,
  directory fsync, list). P0 needs no truncate: torn WAL tails are never truncated in place
  (ADR-0002). Production uses `StdVfs`.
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
- `loom` is used for the commit-section, publication and snapshot-registry core (ADR-0003,
  ADR-0006), where real atomics and locks are involved.

## Alternatives considered

- **Kill-the-process tests on a real filesystem:** realistic, but slow, non-deterministic and
  dependent on the filesystem. Can be added later as a smoke test.
- **Fail points (`fail` crate) only:** injects errors but does not model lost unsynced data.

## Consequences

- Engine code must not call `std::fs` or spawn threads directly; the only exception is the
  `ThreadExecutor` in `rizzdb-txn` (amended 2026-11-01 with the Phase 4 spec). Reviews check this, and a
  clippy `disallowed_methods` lint enforces it.
- Engine code that blocks (locks, waiting on a queue) must be usable from the deterministic
  executor. The Phase 2 spec defines how blocking maps onto it.
- `SimVfs` is a meaningful amount of code. It is built minimally in Phase 1 and extended only
  when a phase needs it.

## Amendments (Phase 7 spec, 2026-11-01)

- The experiment binary `rizzdb-experiment` (crate `rizzdb-bench`) may spawn threads. It is a test
  harness, not engine code; its crate-level `allow` names this amendment.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- **Differs from the code, with no later decision:** there is no seeded deterministic executor that runs all simulation concurrency. Deterministic tests use no executor and call `Engine::maintain`, or step hand-written manual executors; `ThreadExecutor` is the only `Executor` in engine code.
- The `Vfs` has grown: `read_at`, `sync_data`, `random_u64` (ADR-0018), `create_preallocated` (Phase 20, P2 decision log row 12), and `lock`, `exists`, `export`, `local_dir` (ADR-0038).
- Still holds: `StdVfs` and `SimVfs`, 512-byte sectors, injected write and sync failures, `RIZZDB_SEED`, the disallowed-methods list.

### 2026-11-26, Phase 29a

`Vfs::local_dir` is removed with the vestiges of the cut hard-link export, and `Vfs::export`
returns the bytes copied (ADR-0038's Phase 29a amendment).

### 2026-12-07, ISS-0166

`VfsReadFile` adds `supports_parallel_reads(&self) -> bool` (default `false`) and
`read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>>` (default sequential loop over
`read_at`). `StdVfs`'s Unix read handle (`StdFile`) returns `true` and backs multi-range
`read_many` calls with a lazy, bounded process-wide OS `pread` worker pool (16 threads, caller
participates so batches cannot deadlock), keeping `rizzdb-lsm` and all higher engine crates
thread-free and `loom`-clean while `SimVfs` remains strictly sequential and deterministic.
Wrappers (`ReadAheadFile`, `CheckedReadFile`) forward both methods.

### 2026-12-08, ISS-cath

`VfsReadFile` adds `read_many_files(&self, requests: &[(Arc<dyn VfsReadFile>, u64, usize)]) -> Result<Vec<Vec<u8>>>` (default sequential loop over `file.read_at(offset, len)`). `StdFile` executes multi-request batches across one or more handles on the same lazy bounded `ReadPool`, allowing `rizzdb-lsm` to batch cold entry-block and column-chunk reads across multiple disjoint runs in one parallel wave while remaining thread-free and `loom`-clean. Wrappers (`ReadAheadFile`, `CheckedReadFile`) forward `read_many_files`.

### 2026-12-10, ISS-0017

- **Deterministic background executor (`ADR-0042` decision 7, closed):** `rizzdb-txn` provides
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

### 2026-12-11, ISS-zgnp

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
  so production builds carry zero extra dependencies (`ADR-0050`).
- **CI integration:** Runs as `RUSTFLAGS="--cfg shuttle -D warnings" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib shuttle_` in `nightly.yml` and full `scripts/check-closeout.py`.
