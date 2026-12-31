# ADR-0072 — Table definitions are shared, not copied, across catalog readers

- **Status:** accepted
- **Created:** 2026-12-14
- **Amends:** [ADR-0012](0012-catalog-ddl-and-manifest.md)
- **Amended by:** [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)
- **Related:** [ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md)

## Context

A short statement reads its table's definition several times: the binder, the logical
binder, the scan schema, the physical planner, the plan's schema check, and the scan cursor
each called `table_def` and got their own copy of the `TableDef` (name, every column's name
and type, key, evolution maps, constraints). For `SELECT COUNT(*) + 1 FROM items WHERE id < 50`
the six to seven copies and their drops cost about 15,000 instructions, a tenth of the
statement. The copies grow with the table's width and its constraints, and every new reader
of the catalog adds one.

## Decision

- The catalog stores each table definition as `Arc<TableDef>` (`CatalogEntry::def`), and
  `Txn::table_def`, `Reader::table_def` and `CatalogLookup::table_def` return
  `Arc<TableDef>`: a read shares the snapshot's definition.
- Plans and bound statements hold the shared definition: `LogicalPlan::TableScan`,
  `BoundFrom::Table`, the physical `Plan` and the SQL physical plans, the FTS, JSON and facet
  plans, and the join tree's leaves.
- A caller that changes a definition (DDL building the next one, a virtual table renumbering
  its id) copies it explicitly (`Arc::unwrap_or_clone`, `(*def).clone()`); nothing changes a
  shared definition in place.
- A reader that builds a definition on the fly (catalog views, virtual tables, test
  catalogs) wraps it once with `Arc::new`.

## Alternatives considered

- **Share the heavy fields inside `TableDef`** (`Arc<[ColumnDef]>` and so on): every DDL path
  that edits a definition would change, and the struct would still be copied field by field.
- **Cache copies per statement:** a second lifetime to keep in step with the transaction's
  catalog (DDL inside a transaction changes it), for the same saving.

## Consequences

- Reading a definition costs one reference-count increment, whatever the table's width.
- Comparing a plan's definition with the reader's (the schema-change check before a scan) is
  a pointer comparison when the catalog has not changed.
- `Reader` and `CatalogLookup` implementations return `Arc<TableDef>`; one that holds a plain
  definition wraps it.

## Amendments

### 2026-12-15 — [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)

Propagates shared `Arc<TableDef>` through `rizzdb-exec::storage::Storage::table_def` and `TableSource::def`.
