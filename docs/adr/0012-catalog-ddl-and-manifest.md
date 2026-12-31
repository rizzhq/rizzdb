# ADR-0012 — Catalog durability, DDL and the manifest

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0022](0022-persisted-representations.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0038](0038-vfs-directory-lock-and-export.md), [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md), [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md), [ADR-0072](0072-table-definitions-are-shared-not-copied-across.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0004](0004-timestamps-and-identifiers.md), [ADR-0007](0007-column-segments-with-delta-merge.md), [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0011](0011-deterministic-io-and-simulation.md)

## Context

WAL commit records carry a `catalog_version` and row mutations that can only be decoded with
the table schema. Several components (checkpointer, compactor, index builder) also need to
record durable metadata. Without one rule, `CREATE TABLE` followed by a crash can make the WAL
undecodable, and concurrent metadata writers can lose each other's updates. This decision was
missing from the original set and came up in the first design review.

## Decision

### DDL

- The initial DDL surface supports `create_table`, `create_index`, `drop_index` and `rebuild_index`.
  Without `alter_table` or `drop_table`, a DDL statement never invalidates an open
  transaction's write set.
- DDL is written to the WAL as a
  `CatalogRecord` ([ADR-0002](0002-logical-only-wal.md)) through the commit section ([ADR-0003](0003-single-commit-sequencer.md)). It consumes a `commit_ts`
  and increments `catalog_version`.
- DDL is initially auto-commit: it cannot be mixed with row mutations in one transaction.
- A DDL statement is durable and visible under the same rules as a row commit.
- A transaction binds tables against its snapshot's catalog. A table created after its
  snapshot is not visible to it.
- A `CommitRecord` carries the catalog version current at its `commit_ts` ([ADR-0002](0002-logical-only-wal.md)). Recovery
  fails with `WalCorrupted` if that version is not the one produced by the checkpoint and the
  `CatalogRecord`s replayed before it.
- The catalog holds **definitions** only: tables, columns, primary keys, projections, indexes.
  It holds no representation contents or lifecycle state.

### Manifest

- The manifest names exactly one checkpoint: its file name, `checkpoint_ts`, length and
  CRC32C. It does not list WAL segments ([ADR-0002](0002-logical-only-wal.md)).
- **Bootstrap:** creating a database durably writes `MANIFEST-1` with an empty checkpoint at
  `checkpoint_ts = 0` before any write is accepted. A directory with no valid manifest but a
  WAL segment holding a valid frame is an error (`ManifestMissing`). Without such a frame,
  nothing was ever acknowledged: the files are leftovers of an interrupted bootstrap, which
  `open` reports as `NotADatabase` and `create` removes.
- Manifests are written as new files `MANIFEST-<n>`, each fsynced, then the directory
  fsynced. `n` is one more than the highest number among all `MANIFEST-*` names, valid or
  not, so leftover files never block a later checkpoint. Recovery uses the highest `n` whose file is valid
  (checksummed).
- **Single writer:** only the checkpointer writes manifests, and it is the only component that
  deletes checkpoints and WAL segments. Other components send it requests.
- **Order of a checkpoint:**
  1. write and fsync the checkpoint file and fsync the directory,
  2. write the new manifest,
  3. only then delete older manifests, checkpoints and WAL segments.
- **Orphan cleanup** at recovery deletes only:
  - temporary files,
  - checkpoint and manifest files **older** than the chosen manifest,
  - WAL segments whose successor segment starts at or below `checkpoint_ts + 1` (so all their
    records are `<= checkpoint_ts`; the last segment is never deleted by this rule).
- Before cleanup, recovery re-persists replayed records with a new checkpoint and a fresh WAL
  segment ([ADR-0002](0002-logical-only-wal.md)).
- If the newest manifest is invalid (for example torn by a crash during step 2), recovery uses
  the highest valid one. This is safe, because step 3 deletes nothing before the new manifest
  is durable. Files **newer** than the chosen manifest (the invalid manifest and the checkpoint
  it would have named) are never deleted automatically; recovery logs them and leaves them in
  place for inspection.

### Secondary representations after recovery

- Column projections and indexes are initially in memory only. After recovery each one starts at
  `REGISTERED`, or not covered, and is rebuilt from the recovered row store through
  `subscribe_at_current()`.
- Queries fall back to the row store until a rebuild completes.

## Alternatives considered

- **DDL only in the manifest:** needs a second durable write per DDL, and the ordering
  against WAL records becomes a cross-file problem.
- **Multiple manifest writers with compare-and-swap:** more concurrency than single-checkpointer manifest updates need.
- **Persisting representation state:** see [ADR-0007](0007-column-segments-with-delta-merge.md) and [ADR-0008](0008-bitmap-index-candidate-superset.md). Deferred to a follow-up persistence design.

## Consequences

- One ordered log defines both data and schema, so recovery is one replay loop.
- Restart time includes rebuilding projections and indexes, which is measured.
- Persisting derived representations later adds manifest entries and a WAL retention rule tied to
  representation coverage.

## Amendments

### 2026-11-01

- The initial DDL surface as built is `create_table`, `create_projection` and `create_index`; `drop_index` is
  omitted initially, and `rebuild_index` is an engine operation (an in-memory reset), not DDL.

### 2026-11-14

Manifest format 1 (one monolithic full-state checkpoint) is no longer read: the format 1 upgrade ([ADR-0018](0018-wal-v2-manifest-v2-and-io.md)) was
removed. A CRC-valid format 1 manifest is unsupported
like a newer binary's (recovery never falls back past it): `open` fails with `Unsupported`
naming it and `create` refuses the directory; no file is removed. The manifest rules of this ADR
hold for manifest v2 as [ADR-0018](0018-wal-v2-manifest-v2-and-io.md) amends them.

### 2026-11-26

Changes from the initial decision:

- The manifest is not one full `MANIFEST-<n>` per install naming one checkpoint: manifest v8 is a snapshot frame plus appended edit frames, rolled by volume, over per-component state ([ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0036](0036-manifest-edit-log.md) decisions 1–3).
- Recovery falls back to an older manifest only for an invalid snapshot frame; an invalid edit is `CheckpointCorrupted`; v1–v7 are refused ([ADR-0036](0036-manifest-edit-log.md) decisions 4 and 7).
- DDL is `create_table`, `add_column`, `rename_column`, `drop_column`, `create_bitmap_index`, `create_ordered_index`, `drop_index`; there are no projections; DDL can invalidate a write set (`SchemaChanged`) ([ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0035](0035-resident-projections-retired.md)).
- The catalog holds one piece of lifecycle state: `IndexReady` for an ordered index ([ADR-0030](0030-online-index-build-and-representation-drops.md) decisions 1 and 6).
- Representations are not all memory-only: bitmap indexes are persisted and loaded ([ADR-0022](0022-persisted-representations.md)) and ordered indexes are table trees ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md)).
- Bootstrap and cleanup skip the `LOCK` file ([ADR-0038](0038-vfs-directory-lock-and-export.md)); runtime cleanup does not list the directory ([ADR-0036](0036-manifest-edit-log.md) decision 6).
- Still holds: DDL as an auto-commit catalog record through the commit section; a single manifest writer.

### 2026-11-26

The earlier amendment's "`open` fails with `Unsupported`" no longer holds: a manifest
of another format is refused with `Error::UnsupportedFormat { file, kind, found, expected }`
(format byte 0 only when CRC-valid), and `create` says `DatabaseExists` for an older one ([ADR-0036](0036-manifest-edit-log.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md)).

### 2026-12-12

Multi-step DDL operations (`DROP TABLE` with indexes, `TRUNCATE`, and future transactional DDL
batches) now commit as a single atomic WAL catalog record (`CatalogChange::Batch(Vec<CatalogChange>)`,
change tag `12`, `CATALOG_KIND_VERSION_7 = 7`) carrying one `commit_ts`, one `catalog_version`, and
one CRC32C frame. Previously `drop_table` and `truncate_table` appended multiple independent WAL
frames and fsynced once, allowing a crash, `SIGKILL`, or WAL segment rollover mid-sequence to replay
a prefix that left a table missing some of its `UNIQUE` indexes (and allowing a mid-sequence
`TransactionTooLarge` to leave unpublished records in the WAL buffer).

`Batch` is non-empty, disallows nested `Batch` entries, validates each sub-operation sequentially
against an incrementally updated catalog view, and replays all-or-nothing during recovery. Single-op
DDL records keep versions `1.=6` unchanged.

### 2026-12-09 — [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md)

Unifies catalog `.sys` and `MANIFEST` magic headers under `RZSYS` / `RZMAN` and rejects legacy `NX*` files with `UnsupportedFormat`.

### 2026-12-11 — [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md)

Persists column `DEFAULT` expressions, `CHECK`/`FOREIGN KEY` constraints, and `ColumnTypeBound`s in `CatalogHistory` (`CATALOG_KIND_VERSION_3..12`).

### 2026-12-12 — [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

Replaces autocommit-only DDL with transactional `StagedCatalog` overlays supporting `ROLLBACK` and `SAVEPOINT`.

### 2026-12-13 — [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md)

Routes all autocommit DDL methods through `EngineInner::run_autocommit_ddl` over the transactional DDL engine.

### 2026-12-14 — [ADR-0072](0072-table-definitions-are-shared-not-copied-across.md)

Stores catalog table definitions as `Arc<TableDef>` (`CatalogEntry::def`) shared zero-copy across catalog and transaction readers.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Replaces [ADR-0022](0022-persisted-representations.md) manifest representation entries with `KIND_INDEX_SEGMENTS` tracking `.seg` files per derived index.
