---
id: ISS-j2xw
title: "Catalog dependency graph, SQL binder arity enforcement, and PG alias keyword grammar"
status: done
priority: P1
milestone: MS-0042
depends: []
created: 2026-12-22
adrs: [ADR-0099]
closed: 2026-12-22
---

# ISS-j2xw — Catalog dependency graph, SQL binder arity enforcement, and PG alias keyword grammar

## Goal

Addresses findings 12 (`SQL-setop-arity`), 13 (`SQL-view-stale-columns`), 24 (`SELECT ... FOR
UPDATE` parse bug), and 26 (`ADD COLUMN serial`, `ISNULL`/`NOTNULL`, `DROP ... CASCADE`,
`NUMERIC` scale accumulation) of the [2026-12-21 review](../reviews/2026-12-21-claude.md), plus
all sibling arity, catalog-dependency, and parser-alias defects found in our codebase audit:

1. **ID-based catalog dependency graph (`pg_depend` pattern):**
   Inspired by `refs/postgres/src/include/catalog/dependency.h:31-40`,
   `refs/postgres/src/backend/catalog/dependency.c:470-1125`, and
   `refs/postgres/src/backend/commands/sequence.c:1610-1715`:
   - Persist explicit object/column dependency edges (`Normal | Auto | Internal`) keyed by stable
     `(TableId, Option<ColumnId>)` / view / sequence IDs rather than raw names.
   - Expand `SELECT *` at `CREATE VIEW` time (matching PostgreSQL so `ALTER TABLE ADD COLUMN`
     never shifts/corrupts view columns or discards explicit column aliases at `ir.rs:2693`) and
     handle `RENAME COLUMN` / `DROP COLUMN` / `DROP TABLE` cleanly without breaking unrelated
     `DROP VIEW` operations (`query/ddl.rs:1239-1271`).
   - Key `SequenceDef.owned_by` by `(TableId, ColumnId)` (`Auto` for `SERIAL`, `Internal` for
     `GENERATED AS IDENTITY`) so `RENAME COLUMN` never disables `GENERATED ALWAYS`, `DROP COLUMN`
     cascades to its owned sequence, `DROP SEQUENCE` respects `RESTRICT`/`CASCADE` (never ignoring
     `cascade: _`), and `DROP SCHEMA CASCADE` checks/cascades cross-schema dependents.
   - Make `DROP TABLE ... CASCADE` / `TRUNCATE ... CASCADE` either cascade cleanly via the
     dependency graph or reject unsupported forms with `0A000` (never a misleading FK error).
2. **Bind-time arity & condition enforcement (eliminating executor panics & silent column drops):**
   - Enforce equal column counts across `UNION`/`INTERSECT`/`EXCEPT` branches (`ir.rs:2391-2476`,
     eliminating the panic at `crates/rizzdb-exec/src/select.rs:479` and silent right-arm truncation)
     and across multi-row `VALUES` tuples (`parser.rs:1564-1616`).
   - Enforce bind-time arity on `INSERT ... SELECT` (`bound.rs:788`, closing the 0-row bypass),
     `IN (subquery)`, scalar subqueries, and `ARRAY(subquery)` (`ir.rs:3438-3497`, closing the
     0-row bypass), and enforce `bind_condition` on searched `CASE WHEN` branches.
   - Reject `ALTER TABLE ADD COLUMN x serial` cleanly (or implement full backfill + sequence)
     instead of silently creating a plain nullable integer; clamp or document `NUMERIC` multiply
     scale accumulation (`(10.0/4)^3`).
3. **Two-set PG/`sqlparser-rs` alias keyword grammar:**
   Inspired by `refs/sqlparser-rs/src/keywords.rs:1267-1368`,
   `refs/sqlparser-rs/src/tokenizer.rs:428-465`, and `refs/postgres/src/include/parser/kwlist.h`:
   - Split `is_clause_keyword` (`crates/rizzdb-sql/src/parser.rs:5185-5234`) into
     `RESERVED_FOR_TABLE_ALIAS` (including `FOR`, `USING`, `ISNULL`, `NOTNULL`, `FETCH`, `INTO`,
     `LATERAL`, `TABLESAMPLE`, core reserved keywords) and `RESERVED_FOR_COLUMN_ALIAS` (PG
     `AS_LABEL` set).
   - Fixes `SELECT * FROM t FOR UPDATE`, stops `SELECT 1 ISNULL`/`NOTNULL` from becoming aliases,
     stops `JOIN (SELECT 1) USING (id)` from silently executing a `CROSS JOIN`, and allows bare
     quoted aliases (`Token::QuotedIdent`, e.g. `SELECT 1 "b c"`).

Reproducers: [`SQL-setop-arity.sql`](../reviews/2026-12-21-claude/SQL-setop-arity.sql),
[`SQL-view-stale-columns.sql`](../reviews/2026-12-21-claude/SQL-view-stale-columns.sql),
[`SQL-misc-p2.sql`](../reviews/2026-12-21-claude/SQL-misc-p2.sql).

When this closes: all reproducers pass, DDL dependency operations enforce `RESTRICT`/`CASCADE`
consistently across tables, columns, views, sequences, and schemas, binder arity checks reject
mismatched shapes even on 0-row queries, and bare table/column alias parsing matches PostgreSQL.

## Outcome

- **ID-based catalog dependency graph & `CREATE VIEW` wildcard expansion (`ADR-0099`, WAL/manifest
  catalog format v11):**
  - Added `Error::DependentObjectsStillExist` (`2BP01`), `ViewDep::{Table, View, Sequence}` on
    `ViewDef.deps`, `SequenceDef.owned_by_id` + `is_owned_by`/`is_owned_by_table`, and
    `SchemaChange::{DropForeignKeysReferencing, DropColumnDefault}` (keeping `evolution.defaults`
    intact so pre-existing short rows retain backfill values) with v11 codec round-trip and v10
    version-gate unit tests.
  - Added `rizzdb_sql::bind_view_definition` with `ScopeEntry` column-origin tracking and
    unambiguous `SELECT *` / `qual.*` byte-span expansion (omitting synthetic derived-table
    qualifiers and skipping ambiguous duplicate-name derived splices).
  - Replaced ad-hoc name re-parsing in DDL with two-phase `RESTRICT`/`CASCADE` graph checks across
    `DROP TABLE`, `ALTER TABLE DROP COLUMN`, `ALTER TABLE RENAME COLUMN`, `DROP VIEW`,
    `DROP SEQUENCE`, `DROP SCHEMA`, and `TRUNCATE ... CASCADE` (including owned-sequence views and
    cross-table column `DEFAULT` references, plus canonicalized `public.`/quoted regclass lookup
    via `parse_qualified_ident`, and `owned_by_id`-backed `pg_get_serial_sequence`).
- **Bind-time arity, condition & grammar hardening:**
  - Enforced bind-time arity across `UNION`/`INTERSECT`/`EXCEPT`, multi-row `VALUES` tuples,
    `INSERT ... VALUES`/`SELECT`, `IN`/scalar/`ARRAY` subqueries, and strict boolean searched
    `CASE WHEN`.
  - Split alias keyword rules into `RESERVED_FOR_TABLE_ALIAS` and `RESERVED_FOR_COLUMN_ALIAS`,
    enabled bare double-quoted column aliases, added postfix `ISNULL`/`NOTNULL`, clamped
    `NumericOp::Mul` scale accumulation, and rejected `ALTER TABLE ADD COLUMN SERIAL/IDENTITY`
    with `0A000`.
- **Verification:** New `catalog_deps_and_binder_arity` suite (5/5 tests), v11 codec & WAL
  version-gate tests, `pgwire_catalog_dependency_and_binder_sqlstates` (`2BP01`/`0A000`/`42601`),
  independent review (all 7 findings resolved), and full `check-closeout.py --pre-push` green.

