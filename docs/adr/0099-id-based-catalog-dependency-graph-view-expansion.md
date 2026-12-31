# ADR-0099 — ID-based catalog dependency graph, view expansion, and PG alias keywords

- **Status:** accepted
- **Created:** 2026-12-22
- **Amends:** [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md), [ADR-0093](0093-persisted-sql-views-set-operations-and-recursive.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)
- **Amended by:** [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md), [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)
- **Related:** [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

## Context

Three structural gaps in catalog metadata and SQL frontend binding caused silent corruption,
executor panics, and syntax incompatibilities:

1. **Name-based catalog links & unexpanded views:** `ViewDef` persisted raw `SELECT *` SQL without
   recorded object/column dependencies, and `SequenceDef.owned_by` stored raw `(table_name,
   col_name)` strings. `ALTER TABLE ADD COLUMN` shifted `SELECT *` view columns and dropped
   explicit aliases; `DROP COLUMN`/`DROP TABLE` left stale or re-bound views; `DROP VIEW`
   re-parsed unrelated views; `RENAME COLUMN` broke `GENERATED ALWAYS AS IDENTITY`; `DROP SEQUENCE`
   ignored `RESTRICT`/`CASCADE`; and `DROP TABLE`/`TRUNCATE ... CASCADE` failed with misleading FK
   errors instead of cascading or reporting `2BP01`.
2. **Missing bind-time arity & condition checks:** `UNION`/`INTERSECT`/`EXCEPT`, multi-row
   `VALUES`, `INSERT ... SELECT`, scalar/`IN`/`ARRAY` subqueries, and searched `CASE WHEN`
   conditions lacked bind-time validation, causing executor panics (`select.rs` slice bounds),
   silent right-arm truncation, and 0-row bypasses.
3. **Single ad-hoc alias keyword list:** One `is_clause_keyword` table omitted `FOR`, `USING`,
   `ISNULL`, `NOTNULL`, and rejected bare `Token::QuotedIdent` aliases, breaking
   `SELECT * FROM t FOR UPDATE`, parsing `ISNULL`/`NOTNULL` as aliases, and turning
   `JOIN (...) USING (id)` into a silent `CROSS JOIN`.

## Decision

1. **ID-based catalog dependencies (`CATALOG_KIND_VERSION_11`):**
   - `ViewDef` expands `SELECT *` / `t.*` to explicit column projections at `CREATE VIEW` time and
     persists `deps: Vec<ViewDep>` keyed by stable `(TableId, Option<ColumnId>)` (plus dependent
     view/sequence names).
   - `SequenceDef` persists `owned_by_id: Option<(TableId, ColumnId)>` alongside display
     `owned_by`, remapped atomically when `TRUNCATE` replaces a table's `TableId`/`ColumnId`s and
     updated on `RENAME COLUMN`. `GENERATED ALWAYS` / `pg_get_serial_sequence` / `DROP COLUMN`
     resolve ownership by `(TableId, ColumnId)`.
   - `DROP TABLE`, `DROP VIEW`, `DROP SEQUENCE`, `DROP SCHEMA`, `ALTER TABLE DROP COLUMN`, and
     `TRUNCATE` enforce 2-phase `RESTRICT`/`CASCADE` over the dependency graph, returning
     `Error::DependentObjectsStillExist` (SQLSTATE `2BP01`) on `RESTRICT` violations and cascading
     atomically inside one transaction on `CASCADE`.
2. **Bind-time arity, boolean conditions, and `NUMERIC` multiply scale cap:**
   - Reject mismatched column counts at bind time for set operations, `VALUES` tuples,
     `INSERT ... SELECT`, and single-column subqueries (`42601`), enforce strict boolean `CASE WHEN`
     conditions (`42804`), reject `ALTER TABLE ADD COLUMN ... SERIAL/IDENTITY` with `0A000`, and
     cap `Decimal` multiplication scale at `s1.max(s2).max(MIN_DIV_SCALE)` so chained
     divisions/multiplications preserve integer headroom without overflowing `38` digits.
3. **Two-set PG alias keyword grammar:**
   - Split alias filtering into `RESERVED_FOR_TABLE_ALIAS` and `RESERVED_FOR_COLUMN_ALIAS`
     (following PostgreSQL `kwlist.h` / `sqlparser-rs`), accept bare `Token::QuotedIdent` aliases,
     and support postfix `ISNULL` / `NOTNULL`.

## Alternatives considered

- **Re-parsing all catalog SQL on every DDL:** Fragile (an unrelated broken view blocks dropping
  other views), slow, and fails to distinguish renamed/recreated tables by identity.
- **Per-value dynamic `Decimal` scale in multiplication:** Breaks [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md) single-scale-per-expression
  agreement between `DESCRIBE` and execution.

## Consequences

- Catalog records written with `deps` or `owned_by_id` emit `CATALOG_KIND_VERSION_11`; legacy v1–v10
  WAL/checkpoint records remain readable with empty `deps` and name-resolved fallback ownership.
- `ALTER TABLE RENAME COLUMN` refuses renaming a column referenced by a persisted view with `2BP01`
  until SQL AST rewriting is introduced, preventing silent view breakage.

## Amendments

### 2026-12-23 — [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

Extends bind-time view qualification to unqualified sequence literals in `nextval`/`currval`/`setval`.

### 2026-12-30 — [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

Adds `ViewDep::Enum(EnumTypeId)` and enforces 2-phase `RESTRICT`/`CASCADE` (`2BP01`) on `DROP TYPE`.
