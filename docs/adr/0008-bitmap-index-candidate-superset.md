# 0008. Bitmap index as candidate superset with recheck

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-5
- **Related:** ADR 0003, ADR 0005, ADR 0006, ADR 0007, ADR 0012, README invariants 1 and 7, README "Unified index framework"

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
- **Pruning** at horizon `H` (ADR 0006): a row's bit for `v` may be removed only if none of the
  row's *retained versions* at `H` (the version visible at `H` plus all newer versions) has
  value `v`.

### Coverage

- The index is built through `subscribe_at_current()` (ADR 0003): backfill at `Tb`, then the
  commit stream from `Tb + 1`.
- Coverage is `[lower, complete_through]` with `lower = max(Tb, H_last_prune)`, where
  `H_last_prune` is the horizon used by the last pruning pass.
- A query at `T` may use the index only if the index is `READY` **and** `T` is in coverage.
  `READY` alone is not sufficient. Otherwise the planner falls back, or a forced access path
  fails with `NotCovered`.

### Queries

- An index query returns candidates. The executor then **rechecks** visibility and the
  predicate at the query snapshot through the row store or the column projection, then applies
  the write-set overlay (ADR 0005).
- Facet counts are computed after recheck and overlay, never from raw bitmap cardinality.

### Lifecycle

- `REGISTERED → BUILDING → CATCHING_UP → READY`, plus `FAILED` and `DROPPED`.
- `CATCHING_UP → READY` happens when `complete_through >= visible_ts` observed at that moment.
- The index **definition** is durable in the catalog (ADR 0012). Bitmaps and lifecycle state
  are in memory only. After recovery every index restarts at `REGISTERED` and is rebuilt.

## Alternatives considered

- **Exact versioned bitmaps (base bitmap at T0 plus delta bitmaps):** no recheck needed, but
  doubles the delta-merge logic of ADR 0007. A possible later optimization once the
  differential tests exist.
- **B-tree on `(category, RowId)`:** better for high cardinality, worse for set operations
  and facets.
- **Persisting bitmaps and `READY` state:** faster restarts, but a persisted `READY` without
  matching durable contents produces false negatives after a crash. Deferred to P1.

## Consequences

- False positives cost performance only. False negatives are prevented by the superset
  invariant and the coverage check, which property tests assert directly.
- Recheck costs a fetch per candidate. Phase 7 measures the false-positive rate to decide
  whether exact bitmaps are worth it.
- Restart cost includes rebuilding all indexes.
