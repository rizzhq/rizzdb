# ADR-0019 — Lock-hold invariant

- **Status:** accepted
- **Created:** 2026-11-02
- **Related:** [ADR-0003](0003-single-commit-sequencer.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)

## Context

Early commits had a 155 ms p95 because GC walked every chain under the store write lock and the
checkpoint encoded the full state under the commit mutex. Shared CI runners also make wall-clock
assertions flaky (stress tests flaked on fixed time thresholds).

## Decision

- **Invariant:** no operation outside the commit section holds a lock or latch the commit
  section waits for longer than a bound.
- **Checked deterministically in CI** as work: at most **N = 1 024 items per hold**, counted by
  instrumentation and asserted by tests. An item is one row (or row chain) for GC, prunes,
  keep-sets and checkpoint reads; one block of at most 1 024 rows for compaction and segment
  builds; one record for catch-up and handover.
- **Measured in a latency run** (manual or nightly, `SimVfs`, the L1 commit-latency workload): p99.9 hold
  time ≤ 1 ms per lock, single-row commit p99 ≤ 5 ms. On `SimVfs` this excludes real `fsync`
  cost; real-disk figures are reported separately.
- **Outside the invariant:** the commit section itself, including the tail of at most N records
  it copies at a generation swap or handover ([MVCC & Transactions](../internals/mvcc-and-transactions.md)).
- Values are revisited after the first measurements.

## Alternatives considered

- **Time limits in CI:** flaky on shared runners.
- **Commit p99 target only:** does not say which lock is to blame.

## Consequences

- Every maintenance operation needs a batch boundary and per-hold counters.
- The invariant gates synchronous maintenance ([MVCC & Transactions](../internals/mvcc-and-transactions.md)).
