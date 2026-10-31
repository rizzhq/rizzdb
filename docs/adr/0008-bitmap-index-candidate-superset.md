# 0008. Bitmap index as candidate superset with recheck

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-5
- **Related:** ADR 0006, ADR 0007, README invariants 1 and 7, README "Unified index framework"

## Context

A facet index on `category` must give exact results at any covered snapshot. Keeping
per-snapshot exact bitmaps (versioned bitmaps) is complex. Correctness must never depend on
the index being exact.

## Decision

- For each distinct value, a `RoaringTreemap` of `RowId.sequence` (one index per partition).
- The bitmap for value `v` is a **superset**: it contains every row that had value `v` in any
  version at or above the GC horizon. Bits are added when a version with `v` is applied. Bits
  are removed only by index compaction, for rows whose every version that is still above the
  horizon has a value other than `v`.
- An index query returns candidates. The executor then **rechecks** visibility and the
  predicate at the query snapshot through the row store or the column projection.
- Coverage uses the same contiguous-prefix `complete_through` as ADR 0007. Lifecycle is
  `REGISTERED → BUILDING → CATCHING_UP → READY` (plus `FAILED`, `DROPPED`), persisted in the
  manifest. Queries may use the index only in `READY`.
- Facet counts are computed after recheck, never from raw bitmap cardinality.

## Alternatives considered

- **Exact versioned bitmaps (base bitmap at T0 plus delta bitmaps):** no recheck needed, but
  doubles the delta-merge logic of ADR 0007. A possible later optimization once the
  differential tests exist.
- **B-tree on `(category, RowId)`:** better for high cardinality, worse for set operations
  and facets.

## Consequences

- The index is "always safe": any bug costs performance, not correctness, if the recheck is
  correct.
- Recheck costs a fetch per candidate. Phase 7 measures the false-positive rate to decide
  whether exact bitmaps are worth it.
