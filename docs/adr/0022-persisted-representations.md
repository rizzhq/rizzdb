# ADR-0022 — Persisted secondary representations

- **Status:** superseded
- **Created:** 2026-11-02
- **Superseded by:** [ADR-0035](0035-resident-projections-retired.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)
- **Superseded in part by:** [ADR-0035](0035-resident-projections-retired.md)
- **Amended by:** [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md), [ADR-0041](0041-foundation-crate-and-index-crate.md)
- **Audit (2026-11-26):** Superseded in part by [ADR-0035](0035-resident-projections-retired.md); amended by [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Related:** amends [ADR-0002](0002-logical-only-wal.md), [ADR-0007](0007-column-segments-with-delta-merge.md), [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0012](0012-catalog-ddl-and-manifest.md); [ADR-0018](0018-wal-v2-manifest-v2-and-io.md)

## Context

P0 keeps only the definitions of projections and indexes durable and rebuilds them after
recovery (0.59 s at 1M rows, growing linearly). The prototype plan made persisted secondary
representations with recovery reconciliation the first P1 item.

## Decision

- Column projections (of row-primary tables) and bitmap indexes are **manifest components**
  ([ADR-0018](0018-wal-v2-manifest-v2-and-io.md)) with their own files and `replay_from`.
- **Projection component:** the current segment ([ADR-0007](0007-column-segments-with-delta-merge.md) format plus schema version, [ADR-0020](0020-stable-column-ids-and-schema-evolution.md))
  at its `T0`; the synchronous delta is not persisted: recovery replays the WAL after the
  component's `replay_from` into it. Compaction writes a new segment file and installs it
  through the checkpointer.
- **Index component:** the bitmaps (Roaring serialization) and the dirty set at the
  component's checkpoint timestamp. Recovery loads them, replays the WAL after `replay_from`,
  and keeps the exactness invariant of [ADR-0008](0008-bitmap-index-candidate-superset.md)'s amendment (rows touched during replay are
  dirty until a prune settles them).
- A representation checkpoint happens at a pinned snapshot outside the commit section, in
  bounded steps ([ADR-0019](0019-lock-hold-invariant.md)).
- A derived component that holds back WAL retention too long is marked `rebuild-required`
  ([ADR-0018](0018-wal-v2-manifest-v2-and-io.md)) and rebuilt after recovery, as in P0.

## What no longer holds

- [ADR-0007](0007-column-segments-with-delta-merge.md), "Durability": projections are no longer rebuilt after every recovery.
- [ADR-0008](0008-bitmap-index-candidate-superset.md): the lifecycle rule that an index starts `REGISTERED` and is rebuilt after recovery.
- [ADR-0012](0012-catalog-ddl-and-manifest.md): "secondary representations after recovery" are rebuilt; now they are loaded.
- [ADR-0002](0002-logical-only-wal.md): "secondary representations do not hold back WAL deletion" now holds only for
  `rebuild-required` components.

## Alternatives considered

- **Keep rebuilding:** recovery time grows with data; not acceptable for data larger than
  memory.
- **Persist the delta too:** unnecessary, since the WAL is replayed into it.

## Consequences

- Recovery time follows the WAL since the last representation checkpoint, not the data size.
- Every representation needs a stable on-disk format with a version byte.

## Amendments (2026-11-03)

Accepted with these clarifications:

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
   portable Roaring), manifest kind 5; `ColumnId`s and `schema_columns` recorded ([ADR-0020](0020-stable-column-ids-and-schema-evolution.md)).

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- Column projections as manifest components with `<id>.seg` files are deleted; the manifest refuses the retired representation kind ([ADR-0035](0035-resident-projections-retired.md) decisions 1 and 5).
- The index file is body version 2 with one section per position ([ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)).
- Still holds for bitmap indexes: a manifest component with its own `replay_from`, `rebuild-required`, the rewrite rule, and load, exact replay and settle at open.

## Amendments (2026-11-29)

### 2026-11-29 — I2: the index file and the checkpoint decisions are in `rizzdb-index`

The index component's file format, its reader with the decode rules X1–X11 and its
writers (`read_index_file`, `write_index_file_buffered`; formerly
`crates/rizzdb-txn/src/index_file.rs`) are the module `rizzdb_index::file`, and the rewrite rule
with the checkpoint's decisions (`decide`, `decide_capture`, `write_rep_file`; formerly
`crates/rizzdb-txn/src/persist.rs`) the module `rizzdb_index::persist`, both unchanged. The
engine's checkpoint capture (which pins the snapshot and takes the commit section) calls
them. The load, the exact replay and the settle at open move with the index writer (I3).

### 2026-11-29 — I3: load, exact replay and settle are in `rizzdb-index`

The loading of persisted
representations at recovery (`load`, `apply`, `end_replay`, `finish_report`; formerly
`crates/rizzdb-txn/src/loaded.rs`) is the module `rizzdb_index::recovery`, and the loaded
writer's inversion, exact replay and end-of-replay settle (`LoadedIndexWriter`) are in
`rizzdb_index::writer`, unchanged; they read the recovered tables through `RowSource` (ADR
0024's amendment of 2026-11-28). The engine's recovery builds their options from its
configuration (`LoadOptions`), calls them at the same points of replay and attaches the
survivors. The decode tests of the index file run in `rizzdb-index` (`file_tests`).
