# 0003. Single commit sequencer and contiguous publication

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-2
- **Related:** ADR 0002, ADR 0004, ADR 0005, README invariant 2, README open question 3

## Context

Readers must never see part of a transaction (invariant 2), and a representation's
`complete_through` watermark must be a contiguous prefix of the commit stream. With
concurrent committers, timestamps can be assigned in one order and become durable in
another, which makes "what is visible" hard to define. P0 values a simple, provable
publication rule over commit throughput.

## Decision

- Transactions execute concurrently and buffer private write sets.
- `commit()` enters a **single serialized commit section** (one mutex) that performs, in order:
  1. conflict validation (ADR 0005),
  2. assignment of `commit_ts = last_commit_ts + 1`,
  3. WAL append and fsync (ADR 0002),
  4. application to the row store,
  5. `visible_ts.store(commit_ts, Release)`.
- Readers take `read_ts = visible_ts.load(Acquire)` and see only versions with
  `commit_ts <= read_ts`.
- If the WAL write or fsync fails, the engine enters a **read-only poisoned state**. It does
  not attempt to retry the commit, because whether the record is durable is unknown.
- Secondary representations consume the commit stream after publication and track their own
  `complete_through`.

## Alternatives considered

- **Parallel commit with an out-of-order durability tracker:** higher throughput, more
  complex visibility rule. Deferred.
- **Group commit:** a contained optimization inside the same section (batch several
  validated transactions per fsync). Deferred, not excluded.
- **Publish before fsync (asynchronous durability):** violates "durable before visible",
  which P0 tests explicitly.

## Consequences

- `visible_ts` is always a contiguous prefix by construction.
- Commit throughput is bounded by fsync latency. That is acceptable for a correctness
  prototype and is measured in Phase 7.
- Fsync failure handling is explicit and testable through the simulated Vfs (ADR 0011).
