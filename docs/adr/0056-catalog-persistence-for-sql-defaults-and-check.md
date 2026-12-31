# ADR-0056 — Catalog persistence for SQL defaults and CHECK constraints, and SQL savepoints

- **Status:** accepted
- **Created:** 2026-12-11
- **Amends:** [ADR-0012](0012-catalog-ddl-and-manifest.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md)
- **Amended by:** [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md), [ADR-0093](0093-persisted-sql-views-set-operations-and-recursive.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md), [ADR-0097](0097-unified-sqlsession-state-machine-in-rizzdb-query.md), [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md), [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md), [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md), [ADR-0132](0132-catalog-wal-v15-persisted-object-comments-and-fk.md)

## Context

Applications and ORMs rely on column `DEFAULT` expressions (including dynamic expressions such as
`CURRENT_TIMESTAMP`), table/column `CHECK` constraints persisted across restarts, and nested
transaction `SAVEPOINT` / `RELEASE` / `ROLLBACK TO` over both embedded SQL and pgwire. RizzDB's
storage crate (`rizzdb-core` / `rizzdb-log` / `rizzdb-txn`) sits below `rizzdb-sql` in the crate
dependency DAG, so `TableDef` cannot embed parsed `rizzdb-sql` ASTs directly, and existing WAL and
catalog records (versions 1 and 2) must remain readable without migration.

## Decision

1. **SQL expressions stored as canonical text in `TableDef::constraints`:** `rizzdb-core` defines
   `CheckConstraint { name: Option<String>, expr: String }` and `TableConstraints { default_exprs:
   BTreeMap<ColumnId, String>, checks: Vec<CheckConstraint> }` on `TableDef`, leaving `ColumnDef`
   and `TableDefInput` unchanged. The SQL layer validates expressions at `CREATE TABLE` time and
   evaluates defaults and `CHECK` predicates on writes (`INSERT`, `UPDATE`, `COPY FROM STDIN`).
   `CHECK` evaluates to pass on `Bool(true)` or `Null` and fails with `Error::CheckViolation`
   (PostgreSQL SQLSTATE `23514`) on `Bool(false)`.
2. **Additive catalog record version 3 (`CATALOG_KIND_VERSION_3 = 3`):** `CatalogChange::CreateTable`
   continues writing v1 (`Reference`) or v2 (`Lsm`/`Column`) records byte-identically when
   `def.constraints.is_empty()`. When non-empty, `encode_record` emits `CATALOG_KIND_VERSION_3`
   with `put_table_def`, `storage_tag`, `default_exprs`, and `checks`. Because `CatalogHistory`
   replays `CatalogRecord`s, constraints automatically survive WAL replay, checkpoints, and reopen.
3. **Named SQL savepoints on top of `TxnSavepoint`:** Both embedded `rizzdb::Connection` and
   `rizzdb-server`'s `SessionState` maintain a `Vec<(String, TxnSavepoint)>` stack. `SAVEPOINT`
   pushes a new entry (shadowing duplicates); `RELEASE` pops the matching entry and all newer ones;
   `ROLLBACK TO` restores the topmost matching savepoint, re-captures it so it remains active for
   repeated rollbacks, and clears `txn_aborted` in `rizzdb-server`. When a statement errors inside
   a pgwire transaction, `state.txn` is kept alive only while savepoints exist, preserving immediate
   snapshot pin release otherwise.

## Alternatives considered

- **Moving `SqlExpr` into `rizzdb-core`:** couples the storage/log crate to the SQL AST and makes
  catalog binary format fragile whenever SQL expression variants change; storing SQL text also
  directly feeds `pg_catalog` / `information_schema` (`pg_attrdef`, `pg_constraint`).
- **Eagerly evaluating `DEFAULT` at `CREATE TABLE`:** breaks dynamic defaults like
  `DEFAULT CURRENT_TIMESTAMP`.

## Consequences

- `rizzdb-core` and `rizzdb-log` stay decoupled from `rizzdb-sql`; future catalog metadata (such as
  `FOREIGN KEY` constraints) can extend `TableConstraints` cleanly.
- `CHECK` enforcement happens in the SQL / `COPY` write paths (raw `Txn::insert` callers bypass SQL
  expression evaluation by design, keeping `rizzdb-txn` independent of `rizzdb-query`).

## Amendments

### 2026-12-11

Extended `TableConstraints` with `foreign_keys: Vec<ForeignKeyConstraint>` (`name`, `columns`,
`parent_table: TableId`, `parent_columns`, `on_delete`, `on_update` with
`ForeignKeyAction::{Restrict, Cascade, SetNull}`) and added additive `CATALOG_KIND_VERSION_4 = 4`
in `crates/rizzdb-log/src/codec.rs` (v1/v2/v3 records remain byte-identical when `foreign_keys` is
empty). Self-referencing foreign keys use sentinel `TableId::new(u32::MAX)` before table-ID
allocation, rewritten to the assigned `TableId` in `Engine::create_table_with_options`. Referential
integrity is enforced transactionally under MVCC snapshot isolation across `INSERT`, `UPDATE`,
`DELETE`, `ON CONFLICT DO UPDATE`, and `COPY FROM STDIN`, failing with `Error::ForeignKeyViolation`
(PostgreSQL SQLSTATE `23503`).

### 2026-12-12

Added `CatalogChange::CreateTableWithIndexes { table: TableDef, indexes: Vec<IndexDef> }` (change
tag `11`) and additive `CATALOG_KIND_VERSION_6 = 6` in `crates/rizzdb-log/src/codec.rs` so
`CREATE TABLE` with inline `UNIQUE` constraints writes a single WAL frame (CRC-protected, one
`commit_ts`, one `catalog_version`) and publishes the table together with all of its already-ready
unique ordered indexes in one drained `committer_section` and one `catalog.swap`. Tables without
inline unique indexes continue emitting `CatalogChange::CreateTable` (`v1`–`v5`) byte-identically.
On recovery and checkpoint reopen, either the table and all its ready unique indexes appear together
or neither appears.

### 2026-12-12

Added `ForeignKeyAction::NoAction` (additive catalog tag byte `3`, preserving existing tags
`0 = Restrict`, `1 = Cascade`, `2 = SetNull`) and `Error::RestrictViolation` (PostgreSQL 19
SQL-standard SQLSTATE `23001`). The SQL parser now maps omitted `ON DELETE` / `ON UPDATE` clauses
and explicit `NO ACTION` to `ForeignKeyAction::NoAction` (reporting `Error::ForeignKeyViolation` /
`23503`, `pg_constraint` code `'a'`), while explicit `RESTRICT` maps to
`ForeignKeyAction::Restrict` (reporting `Error::RestrictViolation` / `23001`, `pg_constraint` code
`'r'`). Existing v4–v6 catalog records remain readable without migration.

### 2026-12-13

Extended `TableConstraints` with `type_bounds: BTreeMap<ColumnId, ColumnTypeBound>` (`SmallInt`,
`Int`, `Varchar(u32)`, `Char(u32)`), added `SchemaChange::AddColumnBounded` (catalog change tag
`13`), and added additive `CATALOG_KIND_VERSION_8 = 8` in `crates/rizzdb-log/src/codec.rs` while
keeping `ColumnDef` and physical `DataType::Int64`/`DataType::Text` unchanged (records without
type bounds remain byte-identical on `v1`–`v7`). Bounds are enforced across `INSERT`, `UPDATE`,
`ON CONFLICT DO UPDATE`, `COPY FROM STDIN`, `DEFAULT` validation, `ALTER TABLE ADD COLUMN`,
`CAST`, `Database::bulk_load`/`insert_rows`, `TRUNCATE TABLE`, WAL replay, and checkpoints,
failing with `Error::NumericOverflow` (`22003`) or `Error::StringDataRightTruncation` (`22001`).

### 2026-12-30

Extended `CheckConstraint` and `ForeignKeyConstraint` with `validated: bool` (default `true`;
exposed via `pg_catalog.pg_constraint.convalidated`) and added additive `CATALOG_KIND_VERSION_12 = 12`
in `crates/rizzdb-log/src/codec/records.rs` supporting migration-grade `ALTER TABLE` `SchemaChange`
variants: `RenameTable` (tag `24`), `SetColumnDefault` (tag `25`), `AddCheck` (tag `26`),
`AddForeignKey` (tag `27`), `DropCheck` (tag `28`), `DropForeignKey` (tag `29`),
`RenameConstraint` (tag `30`), `ValidateConstraint` (tag `31`), and `CatalogChange::RenameIndex`
(tag `32`). Existing `v1`–`v11` catalog records remain readable without migration (legacy `CHECK`
and `FOREIGN KEY` constraints decode with `validated: true`). Structural column/PK mutations that
change a column's physical `DataType`, `nullable` bit, or `primary_key` (`ALTER COLUMN TYPE`,
`SET`/`DROP NOT NULL`, `ADD`/`DROP PRIMARY KEY`) execute as an atomic transactional table rewrite
onto a fresh `TableId` (same `DropTable` + `CreateTableWithIndexes` + FK/sequence-ownership remap
mechanism as `TRUNCATE`), preserving the `columns_extend` ([ADR-0020](0020-stable-column-ids-and-schema-evolution.md)) and `Column` storage `G2`
nullability invariants across historical MVCC snapshots and crash recovery.

### 2026-12-12 — [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

Extends `TxnSavepoint` (`SAVEPOINT` / `ROLLBACK TO`) to roll back staged transactional DDL alongside DML.

### 2026-12-13 — [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md)

Shares `CompiledTableConstraints` and `InsertFkValidator` across `INSERT` and `COPY FROM STDIN`.

### 2026-12-20 — [ADR-0093](0093-persisted-sql-views-set-operations-and-recursive.md)

Persists SQL view definitions (`CatalogChange::{CreateView, DropView}`) in `CatalogHistory` (`CATALOG_KIND_VERSION_9`).

### 2026-12-20 — [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)

Persists multi-schema namespaces and sequences (`CreateSchema`, `DropSchema`, `CreateSequence`, `AlterSequence`, `DropSequence`, `CATALOG_KIND_VERSION_10`).

### 2026-12-22 — [ADR-0097](0097-unified-sqlsession-state-machine-in-rizzdb-query.md)

Consolidates named SQL savepoint stacks and transaction-block state machines from `rizzdb` and `rizzdb-server` into `rizzdb_query::SqlSession`.

### 2026-12-23 — [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

Unifies runtime row-level `FOREIGN KEY` validation in `rizzdb_exec::check_row_foreign_keys` and guards statement savepoints with RAII `StmtSavepointGuard`.

### 2026-12-30 — [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

Persists `CreateEnum`, `AlterEnum`, and `DropEnum` (`CATALOG_KIND_VERSION_13`) across WAL, checkpoints, and transactional DDL.

### 2026-12-30 — [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md)

Persists partial and expression ordered indexes via `CATALOG_KIND_VERSION_14` (ordered index kind tag 6).

### 2026-12-31 — [ADR-0132](0132-catalog-wal-v15-persisted-object-comments-and-fk.md)

Advances catalog WAL persistence to `CATALOG_KIND_VERSION_15` for `ForeignKeyAction::SetDefault` and persisted `COMMENT ON` metadata.
