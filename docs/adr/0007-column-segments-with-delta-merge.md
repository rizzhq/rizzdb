# 0007. Column representation: segments at T0 with delta merge by RowId

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-4
- **Related:** ADR 0003, ADR 0006, README invariants 1 and 5, README "Snapshot-aware column reads", open questions 4 and 5

## Context

Column segments are immutable and efficient to scan, but rows keep changing. The README
requires that a segment's watermark never be used to serve stale answers, and that coverage
be a contiguous applied prefix. We need an exact merge rule and an exact coverage rule.

## Decision

- A **segment** is built from a consistent snapshot `T0` of one partition (holding a pin while
  it is built). It stores the projected columns, plus a `RowId` column, for every row
  visible at `T0`.
- A **delta store** per projection consumes the published commit stream and records, per
  `RowId`, the versions committed after `T0`. Its `complete_through` is the highest `ts`
  such that all commits `<= ts` have been applied.
- A **scan at snapshot `T`** is allowed only if `T0 <= T <= complete_through`. The result is:
  - segment rows whose `RowId` has no delta version in `(T0, T]`,
  - plus, for each `RowId` with delta versions in `(T0, T]`, its newest such version unless
    it is a tombstone.
- Merging is **always by `RowId`, never by segment position**.
- For `T` outside coverage, the projection returns `NotCovered`. The planner falls back to the
  row store. It never returns stale data.
- **Compaction** builds a new segment at `T0' > T0` (pinned), replays deltas up to the current
  `complete_through`, and atomically swaps the projection's `(segment, delta)` pointer.
  Readers holding the old version keep it alive through reference counting. Delta entries
  `<= T0'` are dropped only from the new delta store.
- Snapshots in `[T0, T0')` are no longer covered after the swap unless the old segment is
  retained. In P0 they fall back to the row store.
- Encodings for P0: dictionary for `Text`, delta plus bit-packing for `Int64`, plain for the
  other types. Each segment stores per-column zone maps (min, max, null count).

## Alternatives considered

- **Position-based delete vectors without `RowId`:** smaller, but breaks when rows move
  between segments and makes delta reconciliation position-dependent.
- **Serving older snapshots from segment plus "undo" deltas:** extends coverage backwards,
  but doubles the merge logic. Not needed for P0.

## Consequences

- Segments carry the `RowId` column overhead (compresses well, since sequences are mostly
  increasing).
- Coverage can be checked with two comparisons, which makes the invariant cheap to assert in
  every scan.
- Older snapshots after compaction cost a row-store scan. Phase 7 measures how often that
  happens.
