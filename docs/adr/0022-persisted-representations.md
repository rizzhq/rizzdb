---
id: ADR-0022
title: "Persisted secondary representations"
status: accepted
created: 2026-11-02
superseded-in-part-by: [ADR-0035]
amended-by: [ADR-0033, ADR-0041]
note: "(Phase 14); (Phase 29c: the index file, the checkpoint decisions and the loading in `rizzdb-index`)"
---

# ADR-0022 — Persisted secondary representations

- **Status:** Accepted (2026-11-03, with the Phase 14 spec, amendments below)
- **Audit (2026-11-26):** Superseded in part by ADR-0035; amended by ADR-0033. The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.6; prototype plan sections 1.1 and 7)
- **Related:** amends ADR-0002, ADR-0007, ADR-0008, ADR-0012; ADR-0018

## Context

P0 keeps only the definitions of projections and indexes durable and rebuilds them after
recovery (0.59 s at 1M rows, growing linearly). The prototype plan made persisted secondary
representations with recovery reconciliation the first P1 item.

## Decision

- Column projections (of row-primary tables) and bitmap indexes are **manifest components**
  (ADR-0018) with their own files and `replay_from`.
- **Projection component:** the current segment (ADR-0007 format plus schema version, ADR-0020)
  at its `T0`; the synchronous delta is not persisted: recovery replays the WAL after the
  component's `replay_from` into it. Compaction writes a new segment file and installs it
  through the checkpointer.
- **Index component:** the bitmaps (Roaring serialization) and the dirty set at the
  component's checkpoint timestamp. Recovery loads them, replays the WAL after `replay_from`,
  and keeps the exactness invariant of ADR-0008's amendment (rows touched during replay are
  dirty until a prune settles them).
- A representation checkpoint happens at a pinned snapshot outside the commit section, in
  bounded steps (ADR-0019).
- A derived component that holds back WAL retention too long is marked `rebuild-required`
  (ADR-0018) and rebuilt after recovery, as in P0.

## What no longer holds

- ADR-0007, "Durability": projections are no longer rebuilt after every recovery.
- ADR-0008: the lifecycle rule that an index starts `REGISTERED` and is rebuilt after recovery.
- ADR-0012: "secondary representations after recovery" are rebuilt; now they are loaded.
- ADR-0002: "secondary representations do not hold back WAL deletion" now holds only for
  `rebuild-required` components.

## Alternatives considered

- **Keep rebuilding:** recovery time grows with data; not acceptable for data larger than
  memory.
- **Persist the delta too:** unnecessary, since the WAL is replayed into it.

## Consequences

- Recovery time follows the WAL since the last representation checkpoint, not the data size.
- Every representation needs a stable on-disk format with a version byte.

## Amendments (Phase 14 spec, 2026-11-03)

Accepted with these clarifications ([Phase 14 spec](../archive/phases/phase-14-persisted-representations.md);
decided by agent judgment, delegated 2026-11-02):

1. **Persisted at the checkpoint timestamp from the covered root** (decision 1): a checkpoint
   materializes an attached representation at `C` (segment ⊕ delta, or the index root); the
   in-memory segment's `T0`, compactions and swaps stay in memory without files. Replaces
   "the current segment at its `T0`" and "compaction writes a new segment file and installs it
   through the checkpointer".
2. **Index file = the published root** (bitmaps, D as row sequences, lower, rows);
   the writer's tables are reconstructed at load; replay is exact and D is settled at the end
   of replay (decisions 3, 9). Replaces "rows touched during replay are dirty until a prune
   settles them".
3. **Rewrite rule** `max(checkpoint_wal_bytes / 2, F)` for changed representations; unchanged
   ones are raised; re-persist and `checkpoint_flushing` force a write (decisions 4, 8).
4. **Laggard** = not attached at a capture → `rebuild-required` at that install (decision 5).
5. **Derived content failures rebuild** (file checks, replay panic); manifest-structure
   violations, WAL gaps and truncations are decided as for the other components (decision 6,
   P3).
6. **Loaded representations attach at open** without the handover (decision 7).
7. **Resident in P1** (decision 2); the segment format is pageable; paging is later.
8. Formats: `<id>.seg` (blocks with CRCs, meta region, footer), `<id>.idx` (small-file envelope,
   portable Roaring), manifest kind 5; `ColumnId`s and `schema_columns` recorded (ADR-0020).

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- Column projections as manifest components with `<id>.seg` files are deleted; the manifest refuses the retired representation kind (ADR-0035 decisions 1 and 5).
- The index file is body version 2 with one section per position (ADR-0033).
- Still holds for bitmap indexes: a manifest component with its own `replay_from`, `rebuild-required`, the rewrite rule, and load, exact replay and settle at open.

## Amendments (Phase 29c, 2026-11-29)

### 2026-11-29, Phase 29c I2: the index file and the checkpoint decisions are in `rizzdb-index`

Follows `5c2536f` (Phase 29c item 6, I2; review of item 6, F2: this amendment was due in that
commit). The index component's file format, its reader with the decode rules X1–X11 and its
writers (`read_index_file`, `write_index_file_buffered`; formerly
`crates/rizzdb-txn/src/index_file.rs`) are the module `rizzdb_index::file`, and the rewrite rule
with the checkpoint's decisions (`decide`, `decide_capture`, `write_rep_file`; formerly
`crates/rizzdb-txn/src/persist.rs`) the module `rizzdb_index::persist`, both unchanged. The
engine's checkpoint capture (which pins the snapshot and takes the commit section) calls
them. The load, the exact replay and the settle at open move with the index writer (I3).

### 2026-11-29, Phase 29c I3: load, exact replay and settle are in `rizzdb-index`

In the commit that moves them (Phase 29c item 7, I3). The loading of persisted
representations at recovery (`load`, `apply`, `end_replay`, `finish_report`; formerly
`crates/rizzdb-txn/src/loaded.rs`) is the module `rizzdb_index::recovery`, and the loaded
writer's inversion, exact replay and end-of-replay settle (`LoadedIndexWriter`) are in
`rizzdb_index::writer`, unchanged; they read the recovered tables through `RowSource` (ADR
0024's amendment of 2026-11-28). The engine's recovery builds their options from its
configuration (`LoadOptions`), calls them at the same points of replay and attaches the
survivors. The decode tests of the index file run in `rizzdb-index` (`file_tests`).
