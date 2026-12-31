# ADR-0093 — Persisted SQL views, set operations, and recursive CTEs

- **Status:** accepted
- **Created:** 2026-12-20
- **Amends:** [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0057](0057-virtual-pg-catalog-and-information-schema-views.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)
- **Amended by:** [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md), [ADR-0108](0108-bounded-cte-dag-streaming-spilling-window-and.md), [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)
- **Related:** [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)

## Context

Supporting `CREATE [OR REPLACE] VIEW`, `DROP VIEW`, SQL set operations (`INTERSECT [ALL]`,
`EXCEPT [ALL]`, parenthesized branch `ORDER BY`/`LIMIT`/`OFFSET`), and `WITH RECURSIVE` requires
durable catalog persistence across WAL replay and checkpoints, PostgreSQL-compatible set-operation
precedence without exceeding small debug stacks, and bounded memory/cancellation for fixpoint
evaluation.

## Decision

1. **Persisted views via WAL catalog record v9 (`CATALOG_KIND_VERSION_9`):**
   - `ViewDef { name, sql, columns }` is stored in `rizzdb-core` and persisted via
     `CatalogChange::CreateView` (tag 14) and `CatalogChange::DropView` (tag 15) under
     `CATALOG_KIND_VERSION_9`, keeping v1–v8 records byte-identical when no view DDL is present.
   - Views participate in MVCC catalog snapshots, transactional DDL (`StagedCatalog`), savepoint
     rollback, WAL replay, and checkpoint `CatalogHistory` persistence.
   - `SqlBinder` expands view references into `BoundFrom::Subquery` in an isolated lexical scope
     (preventing caller CTEs or outer correlated columns from leaking into the view definition)
     with cycle detection and a nesting depth cap of 16.
   - `CREATE [OR REPLACE] VIEW` validates the defining query at DDL time, enforces PostgreSQL's
     column-compatibility rules on `OR REPLACE` (existing prefix columns preserve names and types;
     new columns may be appended), and verifies acyclicity. `DROP VIEW` enforces view-on-view
     dependencies (`RESTRICT` default, `CASCADE` drops dependent views).
   - Views are exposed in `pg_catalog.pg_class` (`relkind = 'v'`), `pg_catalog.pg_attribute`,
     `pg_catalog.pg_views`, `information_schema.tables` (`table_type = 'VIEW'`),
     `information_schema.views`, and `information_schema.columns`.
2. **Set operations & parenthesized branches:**
   - The parser folds `UNION`, `EXCEPT`, and `INTERSECT` iteratively inside `parse_select_inner`
     (avoiding extra recursive stack frames) with standard SQL/PostgreSQL precedence (`INTERSECT`
     tighter than `UNION`/`EXCEPT`) and wraps parenthesized branches with branch-local
     `ORDER BY`/`LIMIT`/`OFFSET` as derived subqueries.
   - Pure `UNION [ALL]` keeps the streaming/spilling `UnionRows` operator; chains containing
     `INTERSECT` or `EXCEPT` evaluate left-to-right using `SqlSetKey` multiset counts metered
     through `MemoryManager` with cooperative cancellation checks.
3. **Recursive CTEs (`WITH RECURSIVE`):**
   - Self-referencing CTEs split into anchor and recursive terms, execute in a semi-naive fixpoint
     loop (`eval_recursive_ctes`) binding the working table via `Env::cte_tables`, deduplicate via
     `SqlSetKey` for `UNION`, meter accumulated and working batches against `MemoryManager`, and
     check cooperative cancellation every iteration.

## Alternatives considered

- **Storing parsed ASTs for views instead of SQL text + column schema:** Couples WAL/checkpoint
  compatibility to internal parser AST evolution; storing validated SQL text plus resolved
  `(name, DataType)` columns keeps the on-disk format compact, stable, and directly queryable via
  `pg_views` / `information_schema.views`.
- **Recursive-descent precedence helpers for set operations:** Adding three nested `SelectStmt`-holding
  stack frames per subquery caused stack overflow in deep-subquery debug tests; iterative folding
  in `parse_select_inner` achieves identical precedence with zero extra stack growth.

## Consequences

- View DDL automatically inherits transactionality, savepoint rollback, crash recovery, checkpoint
  persistence, and `pg_catalog`/`information_schema` reflection.
- Future catalog objects (`SEQUENCE`, `SCHEMA`) can follow the same additive `CatalogChange` +
  versioned WAL frame pattern.
- Updatable views (`INSERT`/`UPDATE`/`DELETE` through views) and `SEARCH`/`CYCLE` recursive CTE
  clauses remain out of scope unless demanded later.

## Amendments

### 2026-12-22 — [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md)

Expands `SELECT *` / `t.*` at `CREATE VIEW` time and persists ID-based `ViewDep` edges with 2-phase `RESTRICT`/`CASCADE` enforcement.

### 2026-12-23 — [ADR-0108](0108-bounded-cte-dag-streaming-spilling-window-and.md)

Replaces in-memory `INTERSECT`/`EXCEPT` right-side maps and eager `WithRecursive` buffers with external-sort spilling and RAII `CteSpool`.

### 2026-12-23 — [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

Qualifies sequence literals at `CREATE VIEW` bind time, quotes deparsed view identifiers canonically, and bounds view expansion at 64 / 32,768 nodes.
