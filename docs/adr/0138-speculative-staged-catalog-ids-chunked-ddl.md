# ADR-0138 — Speculative staged catalog IDs, chunked DDL commits, and sequence rebase

- **Status:** accepted
- **Created:** 2027-01-02
- **Amends:** [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)
- **Related:** [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)

## Context

[ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md) assumed two simplifications that break under concurrent DDL/DML and large table-rewriting migrations:

1. Staged DDL allocated virtual `TableId`/`IndexId` values from the same numeric space as committed IDs, risking collisions in shared caches, row-lock tables, and conflict structures before commit.
2. Mixed DDL+DML transactions committed only inside a single `KIND_CATALOG_AND_COMMIT` WAL frame (`<= 16 MiB`), causing large table-rewriting `ALTER TABLE` transactions to fail with `TransactionTooLarge`.
3. Non-transactional `nextval()` / `setval()` sequence advances committed outside `Txn` could be silently overwritten when a concurrent transaction committed a staged `ALTER SEQUENCE` without `RESTART`.

## Decision

1. **Speculative `STAGED_ID_BIT` isolation and commit-time remapping:** Uncommitted catalog objects staged inside a transaction receive high-bit tagged speculative IDs (`STAGED_ID_BIT`). Shared committed structures accept `CommittedTableId`, preventing uncommitted IDs from leaking into global caches or locks. At `COMMIT`, speculative IDs are deterministically remapped to dense committed IDs inside the drained `CommitSection` alongside exhaustive `CommitValidator` DDL/DML constraint conflict checks.
2. **Chunked WAL commits for spilled staged DDL:** When a staged-DDL transaction's write set (such as a streaming `ALTER TABLE` rewrite) spills or exceeds the single-frame budget, `commit_chunked` streams row mutations as `KIND_TXN_CHUNK` frames and carries the atomic `CatalogChange::Batch` inside the final `KIND_TXN_COMMIT` frame ([ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)), preserving all-or-nothing DDL+DML crash atomicity with bounded memory.
3. **Commit-time sequence rebase for non-restarted staged `ALTER SEQUENCE`:** `StagedCatalog` distinguishes explicit `RESTART` operations from metadata-only `ALTER SEQUENCE` changes. At commit (in both single-frame and chunked paths), a non-restarted `AlterSequence` rebases onto concurrent non-transactional `value_only` advances — preserving them if compatible, or returning `WriteConflict` (`40001`) if local and concurrent advances conflict or rebase out of bounds.

## Alternatives considered

- **Keep shared ID space and enforce strict global serialization on DDL start:** Blocks concurrent read/write transactions throughout long migrations and still leaks speculative IDs on rollback.
- **Forbid table-rewriting `ALTER TABLE` inside `BEGIN`:** Breaks standard transactional ORM migration scripts on large tables.

## Consequences

- Uncommitted DDL cannot pollute global caches or conflict tables, large transactional `ALTER TABLE` rewrites stay within `memory_budget`, and concurrent `nextval()` calls are never silently rolled back by non-restarted `ALTER SEQUENCE` commits.

*Current specification:* [MVCC & Transactions](../internals/mvcc-and-transactions.md).
