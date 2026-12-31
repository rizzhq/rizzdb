# ADR-0132 — Catalog WAL v15: persisted object comments and FK SET DEFAULT

- **Status:** accepted
- **Created:** 2026-12-31
- **Amends:** [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0057](0057-virtual-pg-catalog-and-information-schema-views.md)
- **Related:** [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0093](0093-persisted-sql-views-set-operations-and-recursive.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md), [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md), [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

## Context

Supporting PostgreSQL `COMMENT ON` metadata (`pg_description`, `obj_description`, `col_description`)
and `ON DELETE/UPDATE SET DEFAULT` foreign-key actions requires persisting two new durable catalog
structures in WAL and checkpoint records without breaking existing WAL v1–v14 readers or silently
accepting v15 records under downgraded v14 frames.

## Decision

Introduce `CATALOG_KIND_VERSION_15 = 15` in `rizzdb-log` with two additions:

1. **FK `SET DEFAULT` action (`ForeignKeyAction::SetDefault`, tag `4`):**
   - Encoded as `4u8` in `AddForeignKey` (tag `27`) and table constraint blocks.
   - Any catalog record carrying `ForeignKeyAction::SetDefault` (in `CreateTable`,
     `CreateTableWithIndexes`, `AlterTable(AddForeignKey)`, or `Batch`) is framed at
     `CATALOG_KIND_VERSION_15`.
   - Decoding tag `4` under `kind_version < 15` fails with a version-mismatch decode error.

2. **Persisted object comments (`CatalogChange::SetComment`, tag `36`):**
   - Encodes `(target: CommentTarget, comment: Option<String>)` gated on `CATALOG_KIND_VERSION_15`.
   - `CommentTarget` carries a 1-byte discriminant: `0 = Table(TableId)`,
     `1 = Column { table: TableId, column: ColumnId }`, `2 = Index(IndexId)`,
     `3 = View(String)`, `4 = ViewColumn { view: String, column: String }`,
     `5 = Schema(String)`, `6 = Enum(EnumTypeId)`, `7 = Constraint { table: TableId, name: String }`.
   - Comment text is bounded by `MAX_COMMENT_BYTES = 64 * 1024` (64 KiB).
   - Empty strings (`Some("")`) are normalized to `None` (delete comment) before persistence,
     matching PostgreSQL `CreateComments`; empty `Some("")` is rejected on WAL validation.
   - Unchanged catalog records without `SetComment` or `SetDefault` continue encoding at the
     lowest applicable `CATALOG_KIND_VERSION_* <= 14`.

## Alternatives considered

- **In-memory-only comments:** Rejected because `COMMENT ON` metadata must survive restarts,
  checkpoints, crash recovery, and transactional `ROLLBACK` / savepoint rollback.
- **Reusing WAL v14:** Rejected because older v14 decoders cannot interpret tag `36` or FK action
  tag `4`; bumping to v15 guarantees fail-closed downgrade detection.

## Consequences

- Databases containing `COMMENT ON` or `SET DEFAULT` FKs require a v15-capable binary; databases
  without either remain byte-identical on WAL v1–v14.
- `TRUNCATE` and table-rewrite `ALTER TABLE` remap live `Table`/`Column`/`Index`/`Constraint`
  comments onto newly allocated IDs within the same atomic catalog transaction, while `DROP`
  operations clear name-keyed (`View`, `ViewColumn`, `Schema`, `Constraint`) comments.
