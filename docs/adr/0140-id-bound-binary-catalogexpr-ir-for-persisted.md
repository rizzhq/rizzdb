# ADR-0140 — ID-bound binary CatalogExpr IR for persisted CHECK and DEFAULT expressions

- **Status:** accepted
- **Created:** 2027-01-02
- **Related:** [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

## Context

Persisting table `CHECK` constraints and column `DEFAULT` expressions solely as raw SQL text strings breaks silently across schema evolution: `ALTER TYPE ... RENAME TO`, `ALTER TYPE ... RENAME VALUE`, `ALTER TABLE ... RENAME COLUMN`, and `search_path` changes cause stored SQL text to fail re-parsing or resolve against the wrong schema object or enum label.

## Decision

1. **ID-bound binary `CatalogExpr` IR in catalog metadata:** Persist bound `CHECK` and `DEFAULT` expressions as a canonical binary `CatalogExpr` intermediate representation referencing stable numeric IDs (`ColumnId`, `EnumTypeId`, `EnumValue` ordinal, `SequenceId`) rather than mutable SQL names.
2. **Rename-invariant evaluation and deparsing:**
   - Runtime constraint and default evaluation executes directly from the ID-bound `CatalogExpr` without re-parsing SQL text or consulting session `search_path`.
   - `pg_catalog` / `information_schema` / `EXPLAIN` deparsing renders current schema-qualified names and enum labels dynamically from the live `CatalogSnapshot` using the stored IDs.
3. **Catalog WAL persistence:** Store the binary `CatalogExpr` payload inside the catalog snapshot and WAL records alongside legacy display metadata so `ALTER TYPE RENAME TO`, `ALTER TYPE RENAME VALUE`, and `ALTER TABLE RENAME COLUMN` require zero fragile text rewriting of dependent expressions.

## Alternatives considered

- **SQL text rewriting on every `ALTER` (Variant A):** Requires brittle AST round-tripping across every catalog object on rename, risks quoting/precedence regressions, and still breaks under `search_path` changes.
- **Forbid renaming types, enum labels, or columns referenced by `CHECK`/`DEFAULT`:** Violates standard PostgreSQL DDL compatibility and breaks routine schema evolution.

## Consequences

- `CHECK` and `DEFAULT` expressions survive column, enum type, and enum label renames with zero drift and zero re-parse cost on DML execution.
- New expression operators permitted inside `CHECK`/`DEFAULT` must define a canonical `CatalogExpr` variant and binary codec version.

*Current specification:* [SQL & Types](../internals/sql-and-types.md).
