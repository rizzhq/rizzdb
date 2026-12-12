---
id: ISS-yebh
title: "Keep CHECK bound to the same column across renames"
status: done
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
closed: 2026-12-12
---

# ISS-yebh — Keep CHECK bound to the same column across renames

## Goal

Keep a CHECK on its original column across RENAME COLUMN and subsequent reuse of the
old name. In [Astra's review](../reviews/2026-12-11-astra.md#schema-changes), a valid
write fails with 42703 after a rename, then a negative amount passes once the old name is
reused for a different column.

Maintain expression identity across schema changes or reject an unsupported change atomically.
Include quoted identifiers, strings equal to a column name and multi-column checks. Validate
introspection, INSERT, UPDATE, COPY, checkpoint and reopen for row and column tables.

## Behavior

- **Deterministic SQL-aware `CHECK` identifier rewriting inside `TableDef::evolve` (`crates/rizzdb-core/src/schema.rs`):**
  - On `SchemaChange::RenameColumn { column, name }`, rewrite every column reference to `old_name`
    in `next.constraints.checks` to `name` using a lexical scanner matching `rizzdb-sql`'s exact
    token grammar (`'...'` strings with `''` escapes, `"..."` quoted identifiers with `""` escapes,
    `--` line comments, nested `/* ... */` block comments, `::`, `.`, `(`, and unquoted
    `[A-Za-z_][A-Za-z0-9_]*` identifiers).
  - Non-column positions are never rewritten: single-quoted string literals (even when equal to
    `old_name`), comments, function call names (`ident(`), table qualifiers (`ident.`), type names
    after `::` or `CAST(... AS <type>)` (including multi-word types), `EXTRACT(<field> FROM ...)`,
    and unquoted SQL keywords/literals (while double-quoted keyword column names like `"order"`
    *are* rewritten). Table-qualified references (`table_name.old_name`) are rewritten only when
    the qualifier matches `self.name`.
  - Replacement identifiers are emitted unquoted when safe (`[A-Za-z_][A-Za-z0-9_]*` and not a SQL
    keyword) and double-quoted with `""` escaping otherwise (e.g., spaces, quotes, or reserved
    words).
  - Because `TableDef::evolve` runs identically during live `ALTER TABLE RENAME COLUMN`, WAL tail
    replay, and checkpoint reopen (without changing the WAL format), renamed `CHECK` constraints
    stay bound to the original column across renames, column swaps, reuse of the old name by a new
    column, `TRUNCATE`, WAL replay, checkpoint, and reopen, and automatically show the updated
    column name in `pg_catalog.pg_constraint` / `pg_get_constraintdef` /
    `information_schema.check_constraints`.
  - On `SchemaChange::DropColumn { column }`, `TableDef::evolve` also rejects dropping any column
    still referenced by a `CHECK` constraint atomically (`Error::InvalidSchema`), closing any
    concurrent DDL or direct-engine bypass while preserving SQL's pre-check error.

## Tests

- `crates/rizzdb-core/src/schema.rs`: unit tests covering `TableDef::evolve` `RenameColumn` /
  `DropColumn` on simple checks, multi-column checks, column swaps, quoted identifiers (`"a""b"`,
  spaces, SQL keyword column names), single-quoted string literals equal to the column name,
  function names equal to the column name (`lower(lower)`), table-qualified references (`t.col`),
  `CAST(... AS type)` / `::type`, `EXTRACT(YEAR FROM ...)`, and comments.
- `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`:
  - `check_constraints_stay_bound_across_rename_reuse_introspection_and_reopen`: exercises both
    `row` (`Lsm`) and `column` (`Column`) storage with simple, multi-column, quoted-identifier,
    and string-literal-colliding `CHECK`s across `RENAME COLUMN`, adding a new column reusing the
    old name, `INSERT`, `UPDATE`, `DROP COLUMN` (rejecting the renamed checked column while
    allowing drop of the reused old-name column), `pg_catalog.pg_constraint` +
    `pg_get_constraintdef` + `information_schema.check_constraints` introspection, WAL reopen, and
    `checkpoint_flushing` + reopen.
- `crates/rizzdb-server/tests/suite/pgwire_basic.rs`:
  - `pgwire_check_constraint_across_rename_copy_and_introspection`: verifies `INSERT`, `UPDATE`,
    `COPY FROM STDIN`, and `pg_get_constraintdef` over `pgwire` after `RENAME COLUMN` and old-name
    reuse.

## Outcome

- Added SQL-lexer-aware `CHECK` column identifier rewriting (`rewrite_check_column_ident`) and
  reference detection (`check_expr_references_column`) in `crates/rizzdb-core/src/schema.rs` and
  wired both into `TableDef::evolve` for `SchemaChange::RenameColumn` and `SchemaChange::DropColumn`.
- Preserves string literals equal to column names, comments, function call names, casts/type
  names, `EXTRACT` fields, and unquoted SQL keywords while rewriting bare, table-qualified, and
  double-quoted column references (including quoting replacements when required) across live DDL,
  WAL replay, checkpoints, `TRUNCATE`, `COPY FROM STDIN`, and `pg_catalog`/`information_schema`
  introspection.
- Added unit, SQL/WAL/checkpoint reopen, and `pgwire`/`COPY` regression tests across both `row`
  and `column` storage; verified with `scripts/check-closeout.py --fast` (`1,440/1,440` `ci`
  nextest passed).


