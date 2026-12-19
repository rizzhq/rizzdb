---
id: ISS-cc21
title: "Resource-exhaustion and hostile-environment faults: allocation failure, fd limits, slow disk, clock jumps"
status: done
priority: P2
milestone: MS-0033
depends: []
created: 2026-12-14
closed: 2026-12-19
---

# ISS-cc21 — Resource-exhaustion and hostile-environment faults: allocation failure, fd limits, slow disk, clock jumps

## Goal

`SimVfs` injects `write`/`fsync` errors, `ENOSPC`, torn writes, and bit-rot, but not allocation
failure (SQLite tests OOM at every allocation), file-descriptor exhaustion, slow or stalled I/O
(latency, not errors), or wall-clock jumps backwards/forwards.

When this closes: tests (simulated where possible) cover allocation failure on bounded paths
(the engine returns an error and stays consistent rather than aborting mid-commit), `EMFILE`
during open/compaction/backup, injected I/O latency and stalls (timeouts, write stalls, and
health probes behave as specified), and `SimClock` jumps (no lost commits, no stuck GC or
timers); each fault class runs in the `ISS-5twg` simulator mix once it exists.

## Outcome

- Added deterministic hostile-environment fault seams:
  - Bounded-path allocation failure: `MemoryManager::set_fail_allocations` / `fail_allocations` (`crates/rizzdb-core/src/memory.rs`) short-circuiting `try_reserve`, `try_claim_bounded`, and `reserve_hard` with `Error::MemoryBudgetExceeded`.
  - File-descriptor exhaustion (`EMFILE`) and deterministic I/O latency/stalls: `SimVfs::set_max_open_handles`, `open_handles_total`, `set_io_delay`, `set_io_stall_matching`, `set_io_delay_hook`, `injected_delay`, and `IoDelayHook` (`crates/rizzdb-log/src/sim.rs`, re-exported from `crates/rizzdb-log/src/lib.rs`), dispatching delay hooks strictly after releasing the `SimVfs` lock.
  - Non-monotonic wall-clock jumps: `SimClock::jump_forward`, `SimClock::jump_backward`, and saturating `SimClock::advance` (`crates/rizzdb-sync/src/clock.rs`).
- Added fast deterministic hostile-environment tests in `crates/rizzdb-txn/tests/fast/hostile_env.rs` (bounded alloc failure, `EMFILE` across open/compaction/backup, clock-driven I/O latency/stalls triggering `PinPolicy::read_write_limit`, and 30d/60d forward/backward clock jumps) plus end-to-end SQL query OOM leak-freedom check in `crates/rizzdb-query/tests/fast/spill_oracle_smoke.rs`.
- Wired `SimFaultKind::{FdExhaustion, SlowIo, AllocFailure}` and `SimOp::JumpClock` into the whole-engine deterministic simulator (`crates/rizzdb-bench/src/sim.rs`).
- **Caught & fixed 3 real engine bugs under hostile fault injection** (with dedicated regression tests):
  1. `Txn::commit_chunked` (`crates/rizzdb-txn/src/txn/commit.rs`) failed to call `engine.poison()` when `WalAppender::append_chunk` or `append_abort` poisoned `WalWriter`, leaving `Engine::poisoned() == false` while later commits/checkpoints failed with `Error::Poisoned` (`chunked_wal_chunk_failure_poisons_engine`).
  2. `Txn::{insert, insert_batch, update, update_columns, apply_row_update, apply_row_delete, delete}` (`crates/rizzdb-txn/src/txn/write.rs`, `txn/mod.rs`) called `maybe_spill()?` *after* mutating `self.writes`/`own_keys`/`indexes`, so a spill I/O error left the failing DML row buffered in the active transaction; moved spill before mutation (`maybe_spill_before`).
  3. `SpilledWriteSet::spill` (`crates/rizzdb-txn/src/txn/spill.rs`) drained `writes` (`std::mem::take`) and `own_keys` (`drain`) *before* writing spill files, silently dropping previously buffered writes on a spill I/O error; rewrote to borrow by reference, clean up partial files on error, and clear both maps only after both runs succeed (`write_set_spill_io_failure_leaves_failed_dml_unapplied`).
- Verified with `release-checked` 1,000,000-op simulator sweep (`--seeds 10 --ops 100000 --first-seed 1`: 1,000,000 ops in `21.85 s`, `45,770 ops/s`, 53,697 commits, 25,686 conflicts, 21 crash restarts, 18 online backups, 2,982 absorbed fault errors, 15 bit-rot probes, 0 failures) and full `scripts/check-closeout.py --pre-push`.

