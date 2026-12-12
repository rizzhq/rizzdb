---
id: ISS-6v2t
title: "Enforce PostgreSQL type bounds (SMALLINT/INT/VARCHAR/CHAR), unified identifier case-folding, and SQLSTATE parity"
status: planned
priority: P1
milestone: MS-0028
depends: [ISS-j1x4]
created: 2026-12-12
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
