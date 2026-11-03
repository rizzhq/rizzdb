# 0019. Lock-hold invariant

- **Status:** Accepted (2026-11-02, with the Phase 10 spec, amendments below)
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.5, question 4)
- **Related:** ADR 0003, 0016; P0 finding F3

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
  it copies at a generation swap or handover (ADR 0016).
- Values are revisited after the first measurements.

## Alternatives considered

- **Time limits in CI:** flaky on shared runners.
- **Commit p99 target only:** does not say which lock is to blame.

## Consequences

- Every maintenance operation needs a batch boundary and per-hold counters.
- The invariant gates synchronous maintenance (ADR 0016).

## Amendments (Phase 10 spec, 2026-11-02)

Accepted with these clarifications ([Phase 10 spec](../specs/phase-10-locks-and-horizons.md)):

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
5. As ADR 0017 amendment 8: row-level record validation moves to a shadow validator in every
   test and bench harness; recovery fails hard on a violating record; a skip option is a
   Phase 13 follow-up.

## Amendments (Phase 11, item 8, 2026-11-03)

Recorded at the close of the measurement item of the
[Phase 11 spec](../specs/phase-11-synchronous-maintenance.md):

1. **Phase 10 amendment 3 (exempt work) is closed:** `Timed::exempt_work` and its counters are
   deleted; every row of the exempt-work table is gone. `Projection` and `Index` holds are
   root-cell clones and swaps (O(1)), and their targets apply: p99.9 under 1 µs in both
   Phase 11 latency runs ([results](../experiments/phase-11-results.md)).
2. **Commit-section installs** of synchronous representations (handover tail, follower tail,
   tail seal, run-merge install, prune install) are commit-section work, outside the
   invariant, but bounded by N items each (64 containers for a prune install) and asserted in
   `tests/work_bound.rs` (`SyncStats` maxima). **Exception** (code review of Phase 11 items 6
   and 7, finding 2): when commits outrun a catch-up, the third follower registration attempt
   and the third handover attach attempt copy the whole remaining tail, which can exceed N;
   such forced installs are counted (`forced_registrations`, `forced_attaches`) and their
   sizes recorded (`max_forced_tail`, `max_forced_attach_records`). None occurred in the
   latency runs; the saturation test with 100-row commits produces them.
