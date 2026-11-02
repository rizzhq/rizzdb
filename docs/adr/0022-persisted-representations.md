# 0022. Persisted secondary representations

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.6; prototype plan sections 1.1 and 7)
- **Related:** amends ADR 0002, 0007, 0008, 0012; ADR 0018

## Context

P0 keeps only the definitions of projections and indexes durable and rebuilds them after
recovery (0.59 s at 1M rows, growing linearly). The prototype plan made persisted secondary
representations with recovery reconciliation the first P1 item.

## Decision

- Column projections (of row-primary tables) and bitmap indexes are **manifest components**
  (ADR 0018) with their own files and `replay_from`.
- **Projection component:** the current segment (ADR 0007 format plus schema version, ADR 0020)
  at its `T0`; the synchronous delta is not persisted: recovery replays the WAL after the
  component's `replay_from` into it. Compaction writes a new segment file and installs it
  through the checkpointer.
- **Index component:** the bitmaps (Roaring serialization) and the dirty set at the
  component's checkpoint timestamp. Recovery loads them, replays the WAL after `replay_from`,
  and keeps the exactness invariant of ADR 0008's amendment (rows touched during replay are
  dirty until a prune settles them).
- A representation checkpoint happens at a pinned snapshot outside the commit section, in
  bounded steps (ADR 0019).
- A derived component that holds back WAL retention too long is marked `rebuild-required`
  (ADR 0018) and rebuilt after recovery, as in P0.

## What no longer holds

- ADR 0007, "Durability": projections are no longer rebuilt after every recovery.
- ADR 0008: the lifecycle rule that an index starts `REGISTERED` and is rebuilt after recovery.
- ADR 0012: "secondary representations after recovery" are rebuilt; now they are loaded.
- ADR 0002: "secondary representations do not hold back WAL deletion" now holds only for
  `rebuild-required` components.

## Alternatives considered

- **Keep rebuilding:** recovery time grows with data; not acceptable for data larger than
  memory.
- **Persist the delta too:** unnecessary, since the WAL is replayed into it.

## Consequences

- Recovery time follows the WAL since the last representation checkpoint, not the data size.
- Every representation needs a stable on-disk format with a version byte.
