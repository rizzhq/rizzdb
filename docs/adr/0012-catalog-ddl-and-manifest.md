# 0012. Catalog durability, DDL and the manifest

- **Status:** Proposed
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

- DDL (`create_table`, `create_index`, `drop_index`, …) is written to the WAL as a
  `CatalogRecord` (ADR 0002) through the commit section (ADR 0003). It consumes a `commit_ts`
  and increments `catalog_version`.
- DDL is auto-commit in P0: it cannot be mixed with row mutations in one transaction.
- A DDL statement is durable and visible under the same rules as a row commit.
- Recovery fails with `WalCorrupted` if a `CommitRecord` references a `catalog_version` that
  no earlier `CatalogRecord` or the checkpoint defines.
- The catalog holds **definitions** only: tables, columns, primary keys, projections, indexes.
  It holds no representation contents or lifecycle state.

### Manifest

- The manifest names the current durable state: the checkpoint file and its
  `checkpoint_ts`, and the list of live WAL segments.
- Manifests are written as new files `MANIFEST-<n>` with a strictly increasing `n`, each
  fsynced, then the directory fsynced. Recovery uses the highest `n` whose file is valid
  (checksummed).
- **Single writer:** only the checkpointer writes manifests, and it is the only component that
  deletes checkpoints and WAL segments. Other components send it requests.
- **Order of a checkpoint:**
  1. write and fsync the checkpoint file and fsync the directory,
  2. write the new manifest,
  3. only then delete older manifests, checkpoints and WAL segments.
- **Orphan cleanup:** at recovery, files in the database directory that the chosen manifest
  does not reference (temporary files, half-written checkpoints, old segments) are deleted.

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
