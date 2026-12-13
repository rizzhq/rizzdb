---
id: ISS-6v2t
title: "Enforce PostgreSQL type bounds (SMALLINT/INT/VARCHAR/CHAR), unified identifier case-folding, and SQLSTATE parity"
status: done
priority: P1
milestone: MS-0028
depends: [ISS-j1x4]
created: 2026-12-12
adrs: [ADR-0056, ADR-0058]
closed: 2026-12-13
---

# ISS-6v2t — Enforce PostgreSQL type bounds (SMALLINT/INT/VARCHAR/CHAR), unified identifier case-folding, and SQLSTATE parity

## Goal

Findings 8, 11, and the user-error `XX000` part of finding 15 of the
[2026-12-12-claude review](../reviews/2026-12-12-claude.md):

- **Type bounds (`22001`/`22003`):** Persist and enforce `SMALLINT` (`i16`), `INT`/`INTEGER`
  (`i32`), `VARCHAR(n)` (max character length), and `CHAR(n)` (blank-padded / max length) on
  `INSERT`, `UPDATE`, `COPY`, `DEFAULT`, and `CAST`, raising PostgreSQL `22003` / `22001` instead
  of silently accepting out-of-range values.
- **Unified PostgreSQL identifier case-folding:** Fold unquoted identifiers (tables, columns,
  indexes, aliases, constraints) to lowercase at parse/bind time and preserve exact case for
  double-quoted identifiers consistently across catalog storage, SQL binding, `pg_catalog`, and
  `information_schema`.
- **User-error `SQLSTATE` parity:** Map user errors (such as immutable PK update, `DROP COLUMN` on
  an indexed column, type mismatches, etc.) to accurate PostgreSQL `SQLSTATE` codes instead of
  `XX000` (internal error).

## Outcome

- **Persisted & enforced PostgreSQL type bounds (`ADR-0056` amendment):**
  - Added `ColumnTypeBound::{SmallInt, Int, Varchar(u32), Char(u32)}`, `Error::StringDataRightTruncation`
    (`22001`), `TableConstraints::type_bounds`, `SchemaChange::AddColumnBounded` (catalog change tag `13`),
    and additive `CATALOG_KIND_VERSION_8 = 8` in `crates/rizzdb-log/src/codec.rs` (v1–v7 records remain
    byte-identical when no type bounds are present).
  - Enforced bounds across `INSERT`, `UPDATE`, `ON CONFLICT DO UPDATE`, `COPY FROM STDIN`, `DEFAULT`
    validation, `ALTER TABLE ADD COLUMN`, explicit `CAST` (truncating `VARCHAR`/`CHAR`, blank-padding
    `CHAR`), `Database::bulk_load`/`insert_rows`, `TRUNCATE TABLE` column remapping, WAL replay, and
    checkpoints, plus updated `information_schema.columns` (`data_type`, `character_maximum_length`,
    `numeric_precision`, `udt_name`).
  - Upgraded epoch-millisecond/nanosecond `INT` columns in `rizzdb-demo-shop` and `rizzdb-otel` schemas
    to `BIGINT` as caught by the new 32-bit `INT` enforcement.
- **Unified PostgreSQL identifier case-folding (`ADR-0058` amendment):**
  - Unquoted identifiers now fold to ASCII lowercase at parse time in `rizzdb-sql` and `rizzdb-server/src/copy.rs`,
    while double-quoted identifiers preserve exact case (rejecting empty `""`).
  - Replaced mixed `eq_ignore_ascii_case` checks in `schema.rs`, `binder.rs`, `rizzdb-query/src/sql/*`,
    `pg_catalog.rs`, and `copy.rs` with exact (`==`) matching so unquoted `Foo`/`FOO`/`foo` resolve to
    `foo`, quoted `"Foo"`/`"ID"` fail with `42P01`/`42703`, and `"Mixed"` / `"Col"` coexist cleanly with
    lowercase `col`.
- **User-error `SQLSTATE` parity (`ADR-0058` amendment):**
  - Expanded `crates/rizzdb-server/src/wire.rs::sqlstate()` so user-facing schema, DML, type, and limit
    errors map to standard PostgreSQL `SQLSTATE` codes (`22001`, `42P01`, `42701`, `42704`, `42804`,
    `42601`, `42P16`, `2BP01`, `25006`, `0A000`, `54000`, `53000`) rather than `XX000`.
- **Verification:** Added permanent unit and integration tests in `rizzdb-log` (v8 codec round-trip),
  `rizzdb-query` (row + column storage type bounds across DML/DDL/`TRUNCATE`/reopen + case-folding),
  `rizzdb-server` (`COPY` type bounds, quoted targets, and `SQLSTATE` parity), and `tests/pg_regress/constraints.sql`.
  `scripts/check-closeout.py --pre-push` (1,506/1,506 tests), `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`,
  and `scripts/tests/verify_pg_compat_test.py` all passed.

