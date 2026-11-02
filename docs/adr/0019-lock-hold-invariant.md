# 0019. Lock-hold invariant

- **Status:** Proposed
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
