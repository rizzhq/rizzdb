# ADR-0017 — Recent-change table for conflicts, and two horizons

- **Status:** accepted
- **Created:** 2026-11-02
- **Related:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

## Context

Commit validation asks the row store whether a row or key changed after `read_ts`. With paged
or columnar authorities that would mean I/O under the commit mutex. A single GC horizon also
lets one long-lived snapshot hold every resource, memory included.

## Decision

- **Recent-change table:** in memory, `RowId → last commit_ts` and `key → last commit_ts`
  (inserts, updates and deletes; a delete records the key the transaction read), written in
  the commit section, read by validation only. Uniqueness at insert time uses
  `Authority::key_owner` at the transaction's snapshot, outside the commit section.
- **Transaction kinds are fixed at begin.** `begin()` starts a read-write transaction;
  `begin_read_only()` and `read_at(ts)` start read-only ones, which reject writes with
  `Error::ReadOnlyTransaction`. Internal pins (representation builds, compactions,
  checkpoints, subscriptions) are *maintenance pins*: version horizon only and never revoked;
  they count toward retained bytes and the flushing rule below like read-only snapshots, and
  long operations re-pin per batch where their result allows it.
- **Two horizons:**
  - *Conflict horizon* = the oldest `read_ts` among read-write transactions that are within
    their age limit (or `visible_ts`). The recent-change table is pruned at it. Because the
    kind is fixed at begin, and a commit checks the transaction's age **before** validation, no
    transaction that can still commit is ever below it.
  - *Version horizon* = the oldest snapshot of any kind, maintenance pins included. It bounds
    old versions, retained generations, delete bitmaps and key-owner history.
- **Pin policy:**
  - Read-write transactions have a **hard age limit** (default 15 minutes, configurable): at
    their next operation or at commit past it they fail with `SnapshotTooOld`.
  - Read-only snapshots are **guaranteed 24 hours** (configurable). Older ones live while
    *retained bytes* stay within the **retention budget** (default: the live data size, at
    least 1 GiB, configurable). Retained bytes = bytes of versions, generations and runs that
    the version horizon keeps and the conflict horizon would not (measured per component at
    prune time). While over budget, the oldest read-only snapshot older than 24 hours is
    revoked (its next read fails with `SnapshotTooOld`) and the horizon is recomputed,
    repeatedly, until under budget or none is older than 24 hours. If the budget is exceeded
    and every read-only snapshot is younger than 24 hours, nothing is revoked: the guarantee
    wins, a metric and a warning report it, and writes continue until the disk is full (`Io`).
  - **Flushing:** in-memory parts (deltas, memtables, old generations) retained only by
    read-only snapshots or maintenance pins older than 60 seconds are flushed to disk as runs
    or segments and released.
- **Clock seam** (amends [ADR-0011](0011-deterministic-io-and-simulation.md)): pin ages use a **monotonic** `Clock` from the engine
  configuration (`Instant`-like: never steps back), a deterministic simulated clock in tests.
  Wall-clock time is used for nothing that decides correctness.

## Alternatives considered

- **One hard age limit for all snapshots:** forbids long analytical queries.
- **Unbounded pins** (PostgreSQL): nothing fails; memory and disk grow without bound.
- **Classifying a transaction at its first write:** needs a check at every first write against
  the last prune; an explicit read-only begin is simpler and lets the engine know the kind
  before pruning.

## Consequences

- Validation never does I/O; its memory is bounded by 15 minutes of writes.
- Applications use `begin_read_only` (or `read_at`) for long queries; a long `begin()` that
  only reads is limited to 15 minutes.
- Disks must hold up to a day of version churn in the worst case; metrics show the oldest
  snapshot's age and the retained bytes.

*Current specification:* [MVCC & Transactions](../internals/mvcc-and-transactions.md).
