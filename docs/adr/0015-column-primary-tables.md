# ADR-0015 — Column-primary tables

- **Status:** accepted
- **Created:** 2026-11-02
- **Amends:** [ADR-0013](0013-authority-interface-and-table-storage.md), [ADR-0014](0014-lsm-row-store.md)
- **Amended by:** [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md)
- **Related:** [ADR-0007](0007-column-segments-with-delta-merge.md), [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md)

## Context

P0 review decision 6 makes column-primary tables a P1 goal: a table whose authoritative rows
are stored column-wise, with inserts, updates and deletes, larger than memory, crash-safe. ADR
0007 defines segments and a delta for a *derived* projection that may lag, be dropped and
rebuilt, and falls back to the row store below its coverage; an authority can do none of that.
By the time an earlier revision was designed, the LSM row store ([ADR-0014](0014-lsm-row-store.md)) and persisted
representations ([ADR-0022](0022-persisted-representations.md)) existed and were crash-tested; RFC 0001 section 8.3 already
noted that the column-primary design "is an LSM in shape".

## Decision

- A column-primary table (`TableStorage::Column`) is an **LSM table** ([ADR-0014](0014-lsm-row-store.md)) whose
  **row-tree runs store their data blocks column-wise** (PAX: the entries of a block grouped by
  column, ≤ 1 024 entries or ≤ 16 KiB per block, FOR packing, per-block dictionaries, validity
  bitmaps, per-block zone maps). The key tree, the memtable (the [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md) delta), freezes,
  flushes, leveled compaction, checkpoints, the manifest entry and recovery are the LSM's.
- MVCC: versions and tombstones carry their `commit_ts` and are resolved by newest-wins merge
  by `(RowId, ts)`; a later version or tombstone is the "timestamped delete" of the earlier one.
  Old runs stay readable for readers holding an old root and are deleted when unreferenced
  (13b retire queue); the authority's lower bound never rises above the version horizon.
- Compaction is forced by memtable size and WAL volume (13b freezes and rule A), so memory and
  WAL retention stay bounded.
- Columnar reads go through `Authority::column_scan` ([ADR-0013](0013-authority-interface-and-table-storage.md) extension): only the requested
  columns are decoded; a block whose zone map excludes the filter skips its value decoding but
  still takes part in the merge (its versions hide older ones).
- Inserts, updates and deletes from the first phase.

## Alternatives considered

- **The original proposal (2026-11-02):** a list of generations of persisted segments with
  delete bitmaps carrying `commit_ts`, plus a synchronous delta; updates and deletes of segment
  rows as delta versions turned into delete-bitmap entries at compaction; old generations kept
  until the version horizon passes; the LSM key index inside the table component; built
  append-only first. Not chosen: it is a second storage engine (segments, a row locator to find
  the position an update deletes, a delete-bitmap compaction beside the segment compaction,
  generation lists, its own checkpoint and recovery path), while the LSM with columnar runs
  gives the same guarantees with machinery already crash-tested in P1. Its advantages
  (segment-scale scans of 100 k-row groups, I/O skipping by zone maps, key → segment position
  point reads) are recorded as P2 candidates, measured against.
- **Append-only only in P1:** fulfils decision 6 only in part.
- **Key index in memory or inside segments:** memory grows with the table (F7), or lookups
  visit every segment.

## Consequences

- Column-primary and row-primary tables share everything above the block: one durability,
  compaction and recovery implementation, and the column-vs-LSM differential mostly exercises
  shared code (the codec and the columnar scan carry the column-specific evidence).
- Every columnar scan merges the sequence, ts and kind sections of every source (memtables,
  level-0 runs, one cursor per level); zone maps save decode CPU, never I/O.
- Point reads probe runs as in [ADR-0014](0014-lsm-row-store.md) and decode one row of a column block (lazily).
- The segment reader that the an earlier revision narrowing expected for paging projections and indexes is
  not built; representation paging moves to P2.
- Old runs retain disk space while a reader's root holds them.

## History

Proposed 2026-11-02 with the segment design above and revised before acceptance on 2026-11-13.

## Amendments

### 2026-11-26

Changes from the initial decision:

- The PAX blocks of at most 1 024 entries or 16 KiB are replaced by run format 2: row groups with per-chunk CRCs, typed encodings and a group directory; an earlier revision blocks are refused ([ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md) decisions 1–4).
- A columnar scan no longer merges every source: it merges only overlapping ranges, and zone maps skip I/O for isolated groups ([ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md)).
- Reads go through `TableReader::scan` with a projection ([ADR-0024](0024-narrow-table-storage-traits.md)).
- Still holds: a column-primary table is an LSM table with the LSM's key tree, memtable, compaction and recovery.

### 2026-12-18 — [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)

Stores large column-primary `Text`/`Json`/`Bytes`/`Array` values out-of-row in `.blb` files via `Encoding::BlobMixed = 13`.

### 2026-12-18 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Replaces `Tree::Keys` on keyed column-primary tables with `Tree::Index(primary_key_index)` (`None` on keyless tables).

### 2026-12-18 — [ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md)

Moves column-primary `LsmAuthority` storage execution into `crates/rizzdb-store` behind the 11-method `TableReader` trait.
