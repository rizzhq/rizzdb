# ADR-0003 — Single commit sequencer and contiguous publication

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0023](0023-group-commit-and-watermarks.md)
- **Audit (2026-11-26):** Amended by [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0023](0023-group-commit-and-watermarks.md). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0004](0004-timestamps-and-identifiers.md), [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0006](0006-snapshot-registry-and-gc-horizon.md), README invariant 2, README open question 3

## Context

Readers must never see part of a transaction (invariant 2), and a representation's
`complete_through` watermark must be a contiguous prefix of the commit stream. With
concurrent committers, timestamps can be assigned in one order and become durable in
another, which makes "what is visible" hard to define. P0 values a simple, provable
publication rule over commit throughput.

## Decision

### Commit section

- Transactions execute concurrently and buffer private write sets.
- `commit()` enters a **single serialized commit section** (one mutex) that performs, in order:
  1. conflict validation ([ADR-0005](0005-snapshot-isolation-first-committer-wins.md)), and preparation of everything step 4 needs (memory for
     the new versions, the encoded record), so that step 4 cannot fail. `RowId`s are not
     allocated here; they are allocated at insert time ([ADR-0004](0004-timestamps-and-identifiers.md)),
  2. assignment of `commit_ts = last_commit_ts + 1`,
  3. WAL append and fsync ([ADR-0002](0002-logical-only-wal.md)),
  4. application to the row store and the PK map,
  5. publication: `visible_ts.store(commit_ts, Release)` and delivery of the commit to the
     commit stream.
- DDL goes through the same section and consumes a `commit_ts` ([ADR-0012](0012-catalog-ddl-and-manifest.md)), so `commit_ts`
  values are dense.
- Readers obtain `read_ts` only through the `SnapshotRegistry` ([ADR-0006](0006-snapshot-registry-and-gc-horizon.md)) and see only
  versions with `commit_ts <= read_ts`.

### Failure handling

- If the WAL write or fsync fails, the call returns `CommitOutcomeUnknown` and the engine
  enters a **read-only poisoned state**. It does not retry, because whether the record is
  durable is unknown. Only a restart (recovery) clears the state.
- Any panic inside the commit section after step 3 has started also poisons the engine
  (a drop guard sets the flag on unwind). Committers check the flag on entry.

### Commit stream

- The commit stream is an in-memory broadcast of **every** published record, row commits and
  DDL alike, delivered in `commit_ts` order from step 5. Consumers advance `complete_through`
  past records that do not concern them, so the stream stays dense.
- A consumer attaches with `subscribe_at_current()`. Under the commit-section lock it returns
  `Tb = visible_ts`, a snapshot pin at `Tb` ([ADR-0006](0006-snapshot-registry-and-gc-horizon.md)) and a receiver whose first message is
  commit `Tb + 1`. No commit can be published between choosing `Tb` and subscribing.
- Every consumer asserts that received `commit_ts` values are dense (`prev + 1`). A gap is a
  bug and fails the representation.
- Each receiver has a bounded queue. A consumer that falls behind by more than the bound is
  disconnected. Its representation goes back to `REGISTERED` and is rebuilt automatically
  ([ADR-0008](0008-bitmap-index-candidate-superset.md)). The committer never blocks on a slow consumer.

## Alternatives considered

- **Parallel commit with an out-of-order durability tracker:** higher throughput, more
  complex visibility rule. Deferred.
- **Group commit:** a contained optimization inside the same section (batch several
  validated transactions per fsync). Deferred, not excluded.
- **Publish before fsync (asynchronous durability):** violates "durable before visible",
  which P0 tests explicitly.
- **Consumers re-reading the WAL:** survives restarts, but ties WAL retention to consumer
  progress. Not needed while secondary representations are rebuilt on recovery ([ADR-0012](0012-catalog-ddl-and-manifest.md)).

## Consequences

- `visible_ts` is always a contiguous prefix by construction.
- Commit throughput is bounded by fsync latency. That is acceptable for a correctness
  prototype and is measured.
- Fsync failure handling is explicit and testable through the simulated Vfs ([ADR-0011](0011-deterministic-io-and-simulation.md)).

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- Group commit is implemented, not deferred: the record is appended in the commit section, a leader fsyncs outside it, and an ordered stage publishes. There are three watermarks, `assigned_ts`, `durable_ts` and `visible_ts`, and `commit_ts = assigned_ts + 1` ([ADR-0023](0023-group-commit-and-watermarks.md)).
- Not every panic after the WAL write poisons the engine: a failing synchronous representation is disconnected and rebuilt; authority or publication failure still poisons ([ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)).
- Cheap secondary representations are applied synchronously in the commit section, not only fed by the commit stream ([ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)).
- Still holds: one commit section, dense timestamps, DDL through the same section, a bounded commit stream that disconnects slow subscribers.
