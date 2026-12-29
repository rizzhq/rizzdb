---
id: ADR-0019
title: "Lock-hold invariant"
status: accepted
created: 2026-11-02
amended-by: [ADR-0034, ADR-0035, ADR-0041]
note: "(Phase 10); (Phase 29c: the lock classes and the commit-section flag in `rizzdb-base`)"
issues: [IS-qxqz, IS-9s41, IS-r041, IS-d2tn]
---

# ADR-0019 — Lock-hold invariant

- **Status:** Accepted (2026-11-02, with the Phase 10 spec, amendments below)
- **Audit (2026-11-26):** Amended by ADR-0034, ADR-0035. The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.5, question 4)
- **Related:** ADR-0003, ADR-0016; P0 finding F3

## Context

P0 commits had a 155 ms p95 because GC walked every chain under the store write lock and the
checkpoint encoded the full state under the commit mutex. Shared CI runners make time limits
flaky (several P0 stress tests flaked on fixed time thresholds).

## Decision

- **Invariant:** no operation outside the commit section holds a lock or latch the commit
  section waits for longer than a bound.
- **Checked deterministically in CI** as work: at most **N = 1 024 items per hold**, counted by
  instrumentation and asserted by tests. An item is one row (or row chain) for GC, prunes,
  keep-sets and checkpoint reads; one block of at most 1 024 rows for compaction and segment
  builds; one record for catch-up and handover.
- **Measured in a latency run** (manual or nightly, `SimVfs`, the P0 L1 workload): p99.9 hold
  time ≤ 1 ms per lock, single-row commit p99 ≤ 5 ms. On `SimVfs` this excludes real `fsync`
  cost; real-disk figures are reported separately.
- **Outside the invariant:** the commit section itself, including the tail of at most N records
  it copies at a generation swap or handover (ADR-0016).
- Values are revisited after the first measurements.

## Alternatives considered

- **Time limits in CI:** flaky on shared runners.
- **Commit p99 target only:** does not say which lock is to blame.

## Consequences

- Every maintenance operation needs a batch boundary and per-hold counters.
- The invariant gates synchronous maintenance (ADR-0016).

## Amendments (Phase 10 spec, 2026-11-02)

Accepted with these clarifications ([Phase 10 spec](../archive/phases/phase-10-locks-and-horizons.md)):

1. **Items:** a row chain walked (reads, GC steps, keep-sets, checkpoint chunks), a change-list
   entry (prunes), a key's `RowId` (key lookups), a record (catch-up), a pin excluded
   (registry). A point read is one item.
2. Only holds outside the commit section report work. The commit-section guard sets a
   thread-local flag in all builds; holds taken while it is set record no work, so CI, latency
   runs and production count the same holds.
3. **Exempt work** in Phase 10, recorded separately in named units: projection compaction
   finish, delta slot compaction, projection scan merge under one hold, copy-on-write clones of
   index bitmaps and dirty set. All are removed in Phase 11; the `Projection` and `Index` p99.9
   hold targets are enforced from Phase 11 and expected to be missed before it.
4. **Single-row commit latency** in the latency run is the duration of the `commit()` call of a
   one-mutation transaction; the from-intended-start figure is reported beside it.
5. As ADR-0017 amendment 8: row-level record validation moves to a shadow validator in every
   test and bench harness; recovery fails hard on a violating record; a skip option is a
   Phase 13 follow-up.

## Amendments (Phase 11, item 8, 2026-11-03)

Recorded at the close of the measurement item of the
[Phase 11 spec](../archive/phases/phase-11-synchronous-maintenance.md):

1. **Phase 10 amendment 3 (exempt work) is closed:** `Timed::exempt_work` and its counters are
   deleted; every row of the exempt-work table is gone. `Projection` and `Index` holds are
   root-cell clones and swaps (O(1)), and their targets apply: p99.9 under 1 µs in both
   Phase 11 latency runs ([results](../archive/experiments/phase-11-results.md)).
2. **Commit-section installs** of synchronous representations (handover tail, follower tail,
   tail seal, run-merge install, prune install) are commit-section work, outside the
   invariant, but bounded: at most N records (attach), N entries (follower registration, tail
   seal), O(runs) (run merge), N codes and 64 containers (prune install). `tests/work_bound.rs`
   asserts these maxima, including that no forced install happened in its workload; it does
   not exercise the forced paths below. **Exceptions** (code reviews of Phase 11 items 6–8),
   both counted and reported:
   - **Forced handover attach:** the third attach attempt applies the whole queue if it holds
     at most 4 N mutations (`forced_attaches`, `max_forced_attach_mutations`); above that the
     handover restarts after `rebuild_backoff` (`attach_overflows`). Tested deterministically
     in `handover.rs` (both paths).
   - **Forced follower registration:** the third registration attempt copies every entry still
     behind: what arrived during the attempt's last catch-up round (at most 8 rounds per
     attempt) plus what arrived while it waited for the commit section (maintenance priority
     bounds each committer's yield to 2 ms). There is no fixed cap: the tail grows with the
     commit rate in entries. Measured maximum 3 300 entries in the W = 16 saturation test with
     100-row commits (debug build), which asserts at most 20 400 (`max_forced_tail`); no
     forced registration in the Phase 11 latency runs.

## Amendments (Phase 20, items 1–3, 2026-11-15)

Recorded with the [Phase 20 spec](../archive/phases/phase-20-commit-pipeline.md) (ADR-0023 decision 8):

1. **New lock class `Durability`** (rank: leaf): the durability leader's state, that is the
   published WAL sync point and the in-progress flag. Holds are O(1) and report no work;
   nothing is locked under it; no thread waits for another while holding it (the condition
   variable releases it, and the leader's `sync_data` runs with no lock held). It is taken with
   nothing held, or under the commit section by the sequence step, DDL and drainers.
   `tests/work_bound.rs` lists it.
2. **The commit section** is held for the sequence step (validation, unsynced WAL append,
   recent-change table) and for publish steps, no longer across the WAL `sync_data`, except a
   rollover's sync of the old segment and a drain's own sync (`durable_ts < assigned_ts` when a
   non-commit holder takes the section). Both are commit-section I/O on the WAL, as before.

### Amendment note (Phase 25a spec, accepted 2026-11-19)

ADR-0034 changes two of the work items listed under "Decision"
([Phase 25 spec](../archive/phases/phase-25-column-format-v2-and-projections-retired.md), items A4 and A6):

- **Compaction.** The item "one block of at most 1 024 rows for compaction" becomes, for format-2
  column runs, one step: at most one input group decoded per source plus one output group
  closed. A group closes at 65 536 entries at the deep target. It can exceed that only by the
  entries of its last sequence, and never exceeds `max_group_entries` (≤ 2^20), which bounds the
  step. Flush and compaction steps hold no lock
  that the commit section waits for: the `rizzdb-lsm` crate takes none, and the install is the
  manifest switch. The change affects maintenance pacing only, not the invariant. The "segment
  builds" item goes with projections in Phase 25b (ADR-0035).
- **Read holds.** A column-primary scan's chunk under the transaction's read guard examines at
  most `work_batch` units. A unit is one row chain, or one group skipped whole by its zone. A
  skip reads no chunk, so its cost per unit is constant.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- The `Projection` hold class and the commit-section installs for the follower tail, tail seal and run merge are deleted with projections; the handover tail and the prune install remain (ADR-0035 decision 4).
- Compaction steps are group steps for format-2 runs; segment builds are gone (noted below, Phase 25a).

## Amendments (Phase 29c, 2026-11-28)

### 2026-11-28, Phase 29c: the commit-section flag and the lock classes live in the foundation

Written after the move it describes (`472a290`, Phase 29c item 5; the review of items 4–5
found it missing, finding 2). The items this ADR's checks rest on left `rizzdb-txn` for the
foundation crate `rizzdb-base` ([Phase 29c spec](../archive/phases/phase-29c-index-crate.md), "The
foundation move"; ADR-0041 decisions 1, 6 and 8), unchanged: the commit-section flag
(`SECTION`, `SectionGuard`, `enter_commit_section`, `enter_cross_check`,
`in_commit_section`) with the WAL-rollover state its guard resets, `LockClass`, the rank
checks (`rank`, `ranked`, `assert_not_held`), `WORK_BOUND` and the lock statistics
(`rizzdb_base::locks`). The work bound, the hold classes and the debug checks are the same; only
their crate changed. The flag's functions are `pub` there (they were `pub(crate)` in one
crate) and `#[doc(hidden)]`: any crate that depends on the foundation could mark a thread as
inside the commit section. The dependency lint of ADR-0041 decisions 2 and 7
(`scripts/check-disallowed.sh`) keeps those crates to `rizzdb-index` and `rizzdb-txn`, and
`rizzdb_txn::locks` re-exports only `BUCKETS`, `LockClass`, `LockStats`, `LockStatsSnapshot`,
`WORK_BOUND` and `rank`, so the engine's API does not carry the flag's functions.

### 2026-12-09, IS-qxqz

Added the token-level `std_locks` rule to `cargo xtask check-disallowed`
(`tools/xtask/src/lint.rs`, proven by `tests/fixtures/locks/std_locks.rs`): every raw
`std::sync::{Mutex, RwLock}` constructor and every `std::sync::RwLock` type in production code of
engine crates (`rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-index`, `rizzdb-txn`,
`rizzdb-query`) must either use `rizzdb_base::sync` or carry an explicit `// lock: <rank or leaf
justification>` marker on the line itself or the line above. Existing engine locks were audited
and annotated (flagging `bulk_gate` explicitly as a temporary unranked gate under `ADR-0051`).

### 2026-12-23, IS-9s41

Split storage-layer LSM flush and per-tree compaction serializers out of `rank::MAINTENANCE` (3)
into a dedicated `rank::STORAGE_MAINT` (6, strictly between `COMMIT` (5) and `MANIFEST` (7),
shifting `MANIFEST..LEAF` to 7..11). Representation maintenance and online index builds
(`rank::MAINTENANCE`, 3) legitimately enter `commit_section()` (`BULK_GATE` (4) -> `COMMIT` (5))
and drain queued chunked commits via `publish_chunked_unlocked`, which finishes `ChunkedL0Builder`
under the LSM flush serializer (`STORAGE_MAINT` (6) -> `MANIFEST` (7)). Storage serializers never
acquire `MAINTENANCE`, `BULK_GATE`, or `COMMIT` and assert `!in_commit_section()`, making the
entire lock graph strictly acyclic.

### 2026-12-28, IS-r041

Replaced manual `locks::ranked(...)` conventions with type-enforced ranked lock wrappers in
`rizzdb-sync` (`RankedMutex<T, RANK>`, `RankedEngineMutex<T, RANK>`, `RankedRwLock<T, RANK>`,
`KeyedRankedMutex<T, RANK>`, and `KeyedRankedEngineMutex<T, RANK>`):

1. Every ranked lock embeds its compile-time rank `RANK` in its type and drops the underlying lock
   guard before popping the thread-local rank stack. Blocking acquisitions (`lock`, `read`, `write`)
   assert rank order before acquiring the underlying primitive; non-blocking acquisitions
   (`try_lock`, `try_read`, `try_write`) call the underlying `try_*` first and assert rank order
   only when the lock is acquired, so legitimate self-contention probes return `None` without false
   panics while acquired out-of-order locks still fail fast. Rank checks run in both debug builds
   and `--cfg shuttle` builds (including release `shuttle` runs) and compile to a zero-sized no-op
   in plain release and `loom` builds.
2. Expanded the rank hierarchy (`0..=17`) to cover segmented derived indexes (`SEG_IO` keyed by
   ascending `IndexId` < `MANIFEST` < `AUTHORITY` < `LSM` < `ROOT` < `SEG_STATE` < `SEG_PUBLISHED`)
   and the multi-granularity lock table (`TABLE_LOCK_SHARD` keyed by ascending shard index <
   `ROW_LOCK_SHARD` keyed by ascending shard index < `WAIT_GRAPH` < `LEAF`).
3. Removed `rank::LEAF` from the equal-rank nesting exemption in `locks::ranked`: equal-rank
   nesting is now allowed only at `rank::GATE`, `rank::AUTHORITY`, and keyed locks acquired in
   strictly ascending key order (`prev_key < key`).

### 2026-12-29, IS-d2tn

Eliminated all remaining unranked `rizzdb_sync::sync` production locks across `rizzdb-seg`,
`rizzdb-store`, and `rizzdb-txn` and locked down the invariant in `cargo xtask check-disallowed`:

1. Extended `rizzdb_sync::locks::rank` (`0..=19`) with `SEG_REGISTRY` (`12`, between `ROOT` and
   `SEG_STATE`, for `SegmentedIndexStore::registry`) and `LSM_INDEX_STATES` (`18`, before
   `LEAF = 19`, for `LsmAuthority::index_states` which updates `LsmAuthority::complete` while
   checking attachment), and added a `#[cfg(loom)]` `RankedGuard<MutexGuard<'a, T>, RANK>::wait`
   impl so ranked condvar waits compile identically under `loom`, `shuttle`, and `std`.
2. Converted every remaining unranked `rizzdb_sync::sync` mutex/rwlock in production code
   (`SegmentedIndexStore::{registry, bytes_mu, open_readers}`, `build::ShardSlot`,
   `BlobCatalog::inner`, `RowCache::shards`, `StorageProgress::generation`, `LsmAuthority`
   metadata/durability/compaction/hook/corrupt/index/mark mutexes, `bulk_sorter::OneShot`,
   `executor::OneShot`, `executor::pool::Shared::state`, `CommitPipeline::{priority_gate,
   chunked_publish}`, `Tasks::{errors, gc_task}`, `SettleState::state`, `ScrubState::cursor`, `EphemeralTable::indexes`,
   `TxnMutableState::row_locks`, `WaiterNode::state`) to typed ranked locks, routed
   `RefAuthority::{opened_at, apply_rows}` through `LockStats`, and fixed three real leaf-lock
   inversions in `LsmAuthority::durability` (`begin_checkpoint`, `install_flush`, `chunked.rs`)
   where `durability` had been held across `index_list()` and `load()`.
3. Added the fail-closed `syn`-based `unranked_sync_locks` rule to `cargo xtask check-disallowed`
   (`tools/xtask/src/lint/safety_rules.rs`, proven by `tests/fixtures/locks/unranked_sync.rs`),
   forbidding direct production calls to `rizzdb_sync::sync::{lock, engine_lock, read, write}`
   and raw `EngineMutex` declarations outside `rizzdb-sync` (except the `LockStats`-managed
   `CommitPipeline::section` field in `rizzdb-txn/src/{lib,open}.rs`).
