# ADR-0008 — Bitmap index as candidate superset with recheck

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)
- **Related:** [ADR-0003](0003-single-commit-sequencer.md), [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0035](0035-resident-projections-retired.md)

## Context

A facet index on `category` must give exact results at any covered snapshot. Keeping
per-snapshot exact bitmaps (versioned bitmaps) is complex. Correctness must never depend on
the index being exact, but a bitmap that *misses* a row (false negative) cannot be repaired
by recheck. So the superset rule and the coverage rule must be precise.

## Decision

### Contents

- For each distinct value, a `RoaringTreemap` of `RowId.sequence` (one index per partition).
- **Superset invariant:** for every snapshot `T` in coverage, every row whose version visible
  at `T` has value `v` is in the bitmap for `v`.
- Bits are added when a version with value `v` is applied (backfill or commit stream).
- **Pruning** at horizon `H` ([MVCC & Transactions](../internals/mvcc-and-transactions.md)): a row's bit for `v` may be removed only if none of the
  row's *retained versions* at `H` (the version visible at `H` plus all newer versions) has
  value `v`. Pruning runs under the index's apply lock, so a concurrently applied commit
  cannot set a bit that pruning then clears.

### Coverage

- The index is built through `subscribe_at_current()` ([ADR-0003](0003-single-commit-sequencer.md)): backfill at `Tb`, then the
  commit stream from `Tb + 1`.
- The backfill pin at `Tb` is released when backfill completes.
- Coverage is `[Tb, complete_through]`. Pruning never needs to raise the lower bound: every
  query holds a pin, so any prune horizon is `<= T` for every admitted query. Implementations
  assert `T >= H_last_prune` in debug builds.
- A reader captures `(bitmaps, complete_through)` atomically, as in [Storage & WAL](../internals/storage-and-wal.md).
- A query at `T` may use the index only if the index is `READY` **and** `T` is in coverage.
  `READY` alone is not sufficient. Otherwise the planner falls back, or a forced access path
  fails with `NotCovered` (or first waits, see `wait_for_coverage` below).

### Queries

- An index query returns candidates. The executor then **rechecks** visibility and the
  predicate at the query snapshot through the row store or the column projection, then applies
  the write-set overlay ([ADR-0005](0005-snapshot-isolation-first-committer-wins.md)).
- Facet counts are computed after recheck and overlay, never from raw bitmap cardinality.

### Lifecycle

- `REGISTERED → BUILDING → CATCHING_UP → READY`, plus `FAILED` and `DROPPED`.
- `CATCHING_UP → READY` happens when `complete_through >= visible_ts` observed at that moment.
- `BUILDING | CATCHING_UP | READY → REGISTERED` when the consumer is disconnected ([ADR-0003](0003-single-commit-sequencer.md))
  or on an explicit `rebuild_index`. The index is then rebuilt in place, and queries fall back
  meanwhile. A build that fails with an error goes to `FAILED`.
- Any state `→ DROPPED` when a `drop_index` record arrives on the commit stream.
- Column projections ([Storage & WAL](../internals/storage-and-wal.md)) use the same lifecycle.
- `wait_for_coverage(T, timeout)` blocks until `complete_through >= T` or the timeout passes.
  Forced-path tests use it so that column and index paths are actually exercised at fresh
  snapshots.
- The index **definition** is durable in the catalog ([MVCC & Transactions](../internals/mvcc-and-transactions.md)). Bitmaps and lifecycle state
  are in memory only. After recovery every index restarts at `REGISTERED` and is rebuilt.

## Alternatives considered

- **Exact versioned bitmaps (base bitmap at T0 plus delta bitmaps):** no recheck needed, but
  doubles the delta-merge logic of [Storage & WAL](../internals/storage-and-wal.md). A possible later optimization once the
  differential tests exist.
- **B-tree on `(category, RowId)`:** better for high cardinality, worse for set operations
  and facets.
- **Persisting bitmaps and `READY` state:** faster restarts, but a persisted `READY` without
  matching durable contents produces false negatives after a crash. Deferred to a dedicated persistence design.

## Consequences

- False positives cost performance only. False negatives are prevented by the superset
  invariant and the coverage check, which property tests assert directly.
- Recheck costs a fetch per candidate. measures the false-positive rate to decide
  whether exact bitmaps are worth it.
- Restart cost includes rebuilding all indexes.

*Current specification:* [Indexes & Derived Segments](../internals/indexes-and-segments.md).

## Amendments

### 2026-12-14 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Persists bitmap and other derived indexes as manifest-registered `.seg` segments with signed deltas rather than rebuilding from scratch on restart.
