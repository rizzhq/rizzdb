# 0007. Column representation: segments at T0 with delta merge by RowId

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-4
- **Related:** ADR 0003, ADR 0005, ADR 0006, ADR 0012, README invariants 1 and 5, README "Snapshot-aware column reads", open questions 4 and 5

## Context

Column segments are immutable and efficient to scan, but rows keep changing. The README
requires that a segment's watermark never be used to serve stale answers, and that coverage
be a contiguous applied prefix. We need an exact merge rule and an exact coverage rule.

## Decision

### Structure

- A **segment** is built from a consistent snapshot `T0` of one partition. The builder
  attaches with `subscribe_at_current()` (ADR 0003), which gives `T0`, a pin at `T0` and the
  commit stream from `T0 + 1`. The segment stores the projected columns, plus a `RowId`
  column, for every row visible at `T0`. The build pin is released when the segment is
  complete; the delta store keeps everything needed after `T0`.
- A **delta store** per projection consumes the commit stream and records, per `RowId`, the
  versions committed after `T0`. Its `complete_through` is the highest `ts` such that all
  commits `<= ts` have been applied.

### Reads

- A reader captures `(segment, delta store, complete_through)` atomically (one `Arc` swap or
  under the apply lock), so it never claims coverage for commits it cannot see.
- A **scan at snapshot `T`** is allowed only if `T0 <= T <= complete_through`. The result is:
  - segment rows whose `RowId` has no delta version in `(T0, T]`,
  - plus, for each `RowId` with delta versions in `(T0, T]`, its newest such version unless
    it is a tombstone.
- Merging is **always by `RowId`, never by segment position**.
- **Zone maps prune segment rows only.** Delta versions are evaluated against the predicate
  independently, so pruning a segment block never hides a newer delta version of a row in
  that block.
- For `T` outside coverage, the projection returns `NotCovered`. The planner falls back to the
  row store, unless the access path is forced, in which case the query fails with
  `NotCovered`. The projection never returns stale data.
- The transaction's own uncommitted writes are added by the executor's overlay (ADR 0005),
  not by the projection.

### Compaction

1. Pin `T0'` and build a new segment at `T0'` (outside any lock).
2. Build a new delta store by replaying the old delta's versions in `(T0', complete_through]`.
3. Take the projection's **apply lock** (the lock the delta consumer holds while applying a
   commit), replay any commits applied since step 2, check
   `new.complete_through == old.complete_through`, and swap the `(segment, delta)` pointer.
4. Readers holding the old version keep it alive through reference counting.

- **Delta retention:** a delta version of a row may be dropped only if a newer delta version of
  the same row has `commit_ts <= H` (ADR 0006). The newest delta version visible at `H`,
  tombstones included, is kept until compaction replaces the segment with one built at
  `T0' >= ` its `commit_ts`. This prevents a deleted row from reappearing from the old segment.
  Delta GC runs under the apply lock.
- Snapshots in `[T0, T0')` are no longer covered after the swap. In P0 they fall back to the
  row store.

### Durability

- In P0, segments and delta stores are **in memory only**. After recovery every projection
  is rebuilt from the recovered row store (ADR 0012).

### Encodings

- Dictionary for `Text`, delta plus bit-packing for `Int64`, plain for the other types.
- Each segment block stores per-column zone maps (min, max, null count).

## Alternatives considered

- **Position-based delete vectors without `RowId`:** smaller, but breaks when rows move
  between segments and makes delta reconciliation position-dependent.
- **Serving older snapshots from segment plus "undo" deltas:** extends coverage backwards,
  but doubles the merge logic. Not needed for P0.
- **Persisting segments in P0:** faster restarts, but requires WAL retention tied to segment
  coverage and a reconciliation path at recovery. Deferred to P1.

## Consequences

- Segments carry the `RowId` column overhead (compresses well, since sequences are mostly
  increasing).
- Coverage can be checked with two comparisons, which makes the invariant cheap to assert in
  every scan.
- Older snapshots after compaction cost a row-store scan. Phase 7 measures how often that
  happens.
- Restart cost includes rebuilding all projections.
