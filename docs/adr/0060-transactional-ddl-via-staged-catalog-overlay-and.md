# ADR-0060 — Transactional DDL via staged catalog overlay and atomic WAL framing

- **Status:** accepted
- **Created:** 2026-12-12
- **Amends:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0012](0012-catalog-ddl-and-manifest.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md)
- **Amended by:** [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md), [ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md)

## Context

Previously, `pgwire` executed catalog DDL inside an explicit transaction block with no prior writes
by dropping the read snapshot and running auto-commit DDL ([ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md)). As a result,
`BEGIN; DROP TABLE t; ROLLBACK;` permanently destroyed `t` while returning `ROLLBACK` with success,
and DDL after DML or active savepoints was rejected with `25001`. ORM migration tools (`sqlx`,
Alembic, Drizzle) routinely wrap multi-statement schema changes and seed writes inside
`BEGIN ... COMMIT`, and users expect `ROLLBACK` and `SAVEPOINT` / `ROLLBACK TO SAVEPOINT` to undo
DDL atomically just like DML.

## Decision

1. **Staged catalog overlay inside `Txn`:** `Txn` gains an optional `StagedCatalog` overlay (`None`
   on DML-only transactions for zero overhead). Catalog DDL (`CREATE TABLE`, `CREATE INDEX`,
   `DROP INDEX`, `DROP TABLE`, `ALTER TABLE ADD/DROP/RENAME COLUMN`) mutates only the transaction's
   private `CatalogSnapshot` overlay using deterministic sequential virtual IDs and ephemeral
   in-memory `Reference` authorities for tables created within the transaction. All `Txn` catalog,
   DML, query, `pg_catalog`, `information_schema`, and constraint checks read through
   `catalog_view()` / `effective_catalog_version()`.
2. **Savepoint & rollback support:** Staged DDL mutations append $O(1)$ truncation marks to `Txn`'s
   incremental undo log (and any `ALTER TABLE` / `DROP TABLE` write-set conformance records
   reversible write undo entries), so `ROLLBACK` and `ROLLBACK TO SAVEPOINT` unwind interleaved DDL
   and DML in exact reverse chronological order with zero disk or catalog side effects.
3. **First-Committer-Wins (FCW) isolation (`40001`):** At `COMMIT` inside a drained `CommitSection`,
   a transaction with staged DDL verifies `latest_catalog_version == base_version` (and that no
   concurrent writes touched existing tables receiving a staged `CREATE UNIQUE INDEX`), returning
   `Error::WriteConflict` (`SQLSTATE 40001`) if any concurrent catalog or conflicting table change
   committed since `BEGIN`. Because `latest_catalog_version == base_version`, every virtual
   `TableId` and `IndexId` allocated during staging matches the committed ID identically.
4. **Single-frame atomic WAL durability:**
   - Pure-DDL transactions commit in one `Record::Catalog` WAL frame (`CatalogChange::Batch` v7,
     [ADR-0012](0012-catalog-ddl-and-manifest.md) amendment).
   - Mixed DDL+DML transactions commit in one `KIND_CATALOG_AND_COMMIT` (`kind = 3, version = 1`)
     WAL frame protected by a single CRC32C and fsync, carrying both the `CatalogRecord` (`ts = T`)
     and `CommitRecord` (`ts = T + 1`, `catalog_version = cat.catalog_version`). Both records are
     applied inside the same drained `CommitSection` and `visible_ts` advances atomically from
     `T - 1` directly to `T + 1`, so neither concurrent readers nor crash recovery can ever observe
     committed DDL without its paired DML (or vice versa).
5. **Uniform SQL & protocol contract:** Embedded `Connection` and `pgwire` both execute catalog DDL
   inside explicit transactions via `Txn` staging (removing the `pgwire` auto-commit workaround).
   `CHECKPOINT` and `COMPACT` remain disallowed inside transaction blocks.

## Alternatives considered

- **Reject all DDL inside `BEGIN` (`25001`):** Breaks `sqlx` / Alembic / Drizzle migrations that
  wrap `CREATE TABLE` in `BEGIN ... COMMIT`.
- **Two separate WAL frames for mixed DDL+DML:** A crash or torn write between the `Catalog` frame
  and `Commit` frame would commit schema changes without paired DML writes, violating atomicity.

## Consequences

- `BEGIN; DROP TABLE t; ROLLBACK;`, `SAVEPOINT` around DDL, and atomic mixed DDL+DML migrations
  work identically across embedded `Connection` and `pgwire` with full MVCC isolation and crash
  atomicity.
- Concurrent DDL transactions serialize via FCW (`40001`) rather than merging independent catalog
  histories; future work could relax non-conflicting concurrent `CREATE TABLE` if needed.
- WAL readers recognize `KIND_CATALOG_AND_COMMIT = 3` (`MIXED_KIND_VERSION_1 = 1`); single-record
  `KIND_COMMIT` and `KIND_CATALOG` frames remain byte-identical.

## Amendments

### 2026-12-13 — [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md)

Eliminates parallel autocommit DDL execution paths by routing autocommit DDL and transactional `TRUNCATE` through `StagedCatalog` and `CommitFence`.

### 2026-12-18 — [ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md)

Replaces `RefAuthority` with `EphemeralTable` for uncommitted tables in `StagedCatalog` overlays.
