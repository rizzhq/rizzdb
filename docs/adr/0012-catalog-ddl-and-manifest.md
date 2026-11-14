# 0012. Catalog durability, DDL and the manifest

- **Status:** Accepted (2026-10-31, with the Phase 1 spec)
- **Date:** 2026-10-31
- **Phase / spec:** phase-1
- **Related:** ADR 0002, ADR 0003, ADR 0004, ADR 0007, ADR 0008, ADR 0011, README invariants 3 and 7

## Context

WAL commit records carry a `catalog_version` and row mutations that can only be decoded with
the table schema. Several components (checkpointer, compactor, index builder) also need to
record durable metadata. Without one rule, `CREATE TABLE` followed by a crash can make the WAL
undecodable, and concurrent metadata writers can lose each other's updates. This decision was
missing from the original set and came up in the first agent review.

## Decision

### DDL

- P0 supports exactly `create_table`, `create_index`, `drop_index` and `rebuild_index`.
  There is no `alter_table` or `drop_table` in P0, so a DDL statement never invalidates an open
  transaction's write set.
- DDL is written to the WAL as a
  `CatalogRecord` (ADR 0002) through the commit section (ADR 0003). It consumes a `commit_ts`
  and increments `catalog_version`.
- DDL is auto-commit in P0: it cannot be mixed with row mutations in one transaction.
- A DDL statement is durable and visible under the same rules as a row commit.
- A transaction binds tables against its snapshot's catalog. A table created after its
  snapshot is not visible to it.
- A `CommitRecord` carries the catalog version current at its `commit_ts` (ADR 0002). Recovery
  fails with `WalCorrupted` if that version is not the one produced by the checkpoint and the
  `CatalogRecord`s replayed before it.
- The catalog holds **definitions** only: tables, columns, primary keys, projections, indexes.
  It holds no representation contents or lifecycle state.

### Manifest

- The manifest names exactly one checkpoint: its file name, `checkpoint_ts`, length and
  CRC32C. It does not list WAL segments (ADR 0002).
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
  segment (ADR 0002).
- If the newest manifest is invalid (for example torn by a crash during step 2), recovery uses
  the highest valid one. This is safe, because step 3 deletes nothing before the new manifest
  is durable. Files **newer** than the chosen manifest (the invalid manifest and the checkpoint
  it would have named) are never deleted automatically; recovery logs them and leaves them in
  place for inspection.

### Secondary representations after recovery

- Column projections and indexes are in memory only in P0. After recovery each one starts at
  `REGISTERED`, or not covered, and is rebuilt from the recovered row store through
  `subscribe_at_current()`.
- Queries fall back to the row store until a rebuild completes.

## Alternatives considered

- **DDL only in the manifest:** needs a second durable write per DDL, and the ordering
  against WAL records becomes a cross-file problem.
- **Multiple manifest writers with compare-and-swap:** more concurrency than P0 needs.
- **Persisting representation state:** see ADR 0007 and ADR 0008. Deferred to P1.

## Consequences

- One ordered log defines both data and schema, so recovery is one replay loop.
- Restart time includes rebuilding projections and indexes, which is measured in Phase 7.
- Persisting representations in P1 will add manifest entries and a WAL retention rule tied to
  representation coverage.

## Amendments (Phase 5 spec, 2026-11-01)

- P0 DDL is `create_table`, `create_projection` (Phase 4) and `create_index`. `drop_index` is not
  in P0; `rebuild_index` is an engine operation (an in-memory reset), not DDL.

## Amendment note (Phase 19, 2026-11-14)

Manifest format 1 (one P0 checkpoint) is no longer read: the format 1 upgrade (ADR 0018) was
removed in Phase 19 by decision D2 ([P2 plan](../p2-plan.md), "Decisions"; [Phase 19
spec](../specs/phase-19-engine-decomposition.md)). A CRC-valid format 1 manifest is unsupported
like a newer binary's (recovery never falls back past it): `open` fails with `Unsupported`
naming it and `create` refuses the directory; no file is removed. The manifest rules of this ADR
hold for manifest v2 as ADR 0018 amends them.
