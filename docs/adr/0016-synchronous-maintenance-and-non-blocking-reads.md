# 0016. Synchronous maintenance of cheap representations and non-blocking reads

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.4, question 5)
- **Related:** amends ADR 0003, 0007, 0008; README invariants 2, 5, 7

## Context

Asynchronous maintenance leaves fresh snapshots uncovered (F5: 93 % of forced column queries
refused). A delta write costs ~190 ns per row against a 760 µs median commit, but today's
locks would make commits wait for scans and whole-bitmap copies.

## Decision

- Each representation declares a mode. **Synchronous** (column delta, bitmap bits, dirty set,
  memtables): applied in the commit section after the authority and before publication.
  **Asynchronous** (segment builds, compaction, rebuilds, expensive future indexes, replicas):
  fed from the change stream with coverage, **one maintenance task per representation** (F4);
  queries wait a bounded time for coverage, then go to the authority.
- **Coverage** of every representation is its own published `applied_through`, never
  `visible_ts`.
- **Failure semantics:** everything that can fail is prepared before the WAL write (extends
  ADR 0003). Each synchronous apply runs under `catch_unwind`, builds privately and publishes in
  one step; a panic disconnects only that representation (atomic lifecycle, checked by queries)
  and it is rebuilt. Only an authority failure poisons the engine.
- **Lifecycle handover:** a new or rebuilt synchronous representation is built asynchronously
  from a pinned snapshot, catches up from the change stream, and attaches under the commit
  section once its backlog is below a bound; it is query-visible only after attaching.
- **Non-blocking reads:** readers load one published root (`Arc`) and never block appends.
  Deltas and memtables are chunked append-only logs with a `RowId` index of immutable sorted
  runs plus an append-only tail, and append-only overflow dictionaries. Bitmaps and the dirty
  set live in one root of persistent maps, copied per touched container and published per
  commit, so a capture is one load. Generation swaps catch up outside the commit section and
  copy a tail of at most N records under it.
- **Reclamation:** `Arc` generations, published by a lock held only for the swap or clone (no
  `unsafe`; loom-modelable). `arc-swap` is the upgrade if contention is measured.
- **Prune** of bitmaps under synchronous apply works per row: rows changed after the keep-sets
  were computed are skipped.

## Alternatives considered

- **Bounded wait for coverage only:** simple, adds latency, does not remove F5.
- **Gap overlay from the change stream:** every query merges recent commits in every
  representation.
- **Epoch reclamation (`crossbeam-epoch`):** requires `unsafe`; a long scan delays all
  reclamation.

## Consequences

- F5 disappears for synchronous representations; the commit section gets longer (group commit
  is decided after measurement, RFC 0001 question 8).
- Loom models are required for the generation swap and the root publication.
