# ADR-0008 — Bitmap index as candidate superset with recheck

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0022](0022-persisted-representations.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0031](0031-bitmap-dirty-only-on-change.md), [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)
- **Related:** [ADR-0003](0003-single-commit-sequencer.md), [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0006](0006-snapshot-registry-and-gc-horizon.md), [ADR-0007](0007-column-segments-with-delta-merge.md), [ADR-0012](0012-catalog-ddl-and-manifest.md)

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
- **Pruning** at horizon `H` ([ADR-0006](0006-snapshot-registry-and-gc-horizon.md)): a row's bit for `v` may be removed only if none of the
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
- A reader captures `(bitmaps, complete_through)` atomically, as in [ADR-0007](0007-column-segments-with-delta-merge.md).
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
- Column projections ([ADR-0007](0007-column-segments-with-delta-merge.md)) use the same lifecycle.
- `wait_for_coverage(T, timeout)` blocks until `complete_through >= T` or the timeout passes.
  Forced-path tests use it so that column and index paths are actually exercised at fresh
  snapshots.
- The index **definition** is durable in the catalog ([ADR-0012](0012-catalog-ddl-and-manifest.md)). Bitmaps and lifecycle state
  are in memory only. After recovery every index restarts at `REGISTERED` and is rebuilt.

## Alternatives considered

- **Exact versioned bitmaps (base bitmap at T0 plus delta bitmaps):** no recheck needed, but
  doubles the delta-merge logic of [ADR-0007](0007-column-segments-with-delta-merge.md). A possible later optimization once the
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

## Amendments

### 2026-11-01

- Coverage, not `READY`, decides whether a query may use the index (`CatchingUp` or `Ready`),
  as for projections. Coverage is `[max(Tb, pruned), complete_through]`.
- Lifecycle is the shared `Registered → CatchingUp → Ready`; `BUILDING` is the synchronous build
  step; `FAILED` and `DROPPED` are omitted initially (no `drop_index`).
- Pruning is two-step: compute per-row keep-sets under the store read lock (recording
  `applied_through`), then apply under the index write lock only if nothing newer was applied
  and no reset happened. The store lock and an index lock are never held together.
- Indexed columns are initially restricted to `NOT NULL`.

### 2026-11-01

- The bitmaps stay a candidate superset, but the index also keeps a **dirty set** D: rows
  touched by a pumped commit since the last prune that settled them. Invariant: for every
  snapshot in the index's coverage and every row outside D, a bit is set iff the row's visible
  version has that value. Only candidates in D are rechecked against the row store; the others
  are answered from the bitmap alone.
- A prune at horizon `H` removes a row from D only if its last pumped commit is at or below
  `H` and it is reclaimed or has a single retained version, visible at `H` (a row with newer
  versions, pumped or not, stays dirty: their values keep old bits alive).
- D is captured with the bitmaps under one read lock (atomic capture, unchanged).
- Facet counts use bitmap cardinalities for rows outside D, rechecks for rows in D, then the
  write-set overlay; "never from raw bitmap cardinality" above is superseded for rows outside
  D.

### 2026-11-26

Changes from the initial decision:

- The index is applied synchronously in the commit section on a persistent root, not fed from the commit stream and pruned under an apply lock; the lifecycle is `Registered`, `Building`, `CatchingUp`, `Attached`, `Disconnected`, `Failed` ([ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)).
- Bitmaps are persisted as manifest components and replayed, not rebuilt after every recovery ([ADR-0022](0022-persisted-representations.md)).
- The per-value structure is `PBitmap` (shared roaring containers), not `RoaringTreemap`.
- A row becomes dirty only when its indexed value changes, not on every touch ([ADR-0031](0031-bitmap-dirty-only-on-change.md)).
- An index covers 1–16 column positions with optional numeric bands, not one NOT NULL column ([ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)).
- `drop_index` exists ([ADR-0030](0030-online-index-build-and-representation-drops.md)). The recheck through the column projection is gone ([ADR-0035](0035-resident-projections-retired.md)).
- Still holds: the bitmap is a candidate superset and every answer is rechecked for exactness.

### 2026-12-07 — [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md)

Extends candidate-superset roaring bitmaps and dirty-set rechecks to dynamic JSON path indexes (`IndexKind::JsonBitmap`).

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Replaces resident `PBitmap` roots and `.idx` snapshots with manifest-registered `.seg` base and signed-delta segments.

### 2026-12-23 — [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)

Unifies bitmap index build/retry lifecycle (`BuildState`) and `ENOSPC` fallback into `SegmentedIndexStore`.
