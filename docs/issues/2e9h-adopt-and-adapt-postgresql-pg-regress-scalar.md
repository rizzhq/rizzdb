---
id: ISS-2e9h
title: "Adopt and adapt PostgreSQL pg_regress scalar, expression, DML, and constraint suites as a live differential gate"
status: planned
priority: P1
milestone: MS-0027
depends: [ISS-4zqk, ISS-xeye]
created: 2026-12-12
---

# ISS-2e9h — Adopt and adapt PostgreSQL pg_regress scalar, expression, DML, and constraint suites as a live differential gate

## Goal

Today `scripts/verify-pg-compat.py` runs only a small hand-authored Python list (`144` checks)
rather than PostgreSQL's own internal regression test suite (`refs/postgres/src/test/regress/sql/`,
245 files). Running adapted upstream `pg_regress` files statement-by-statement against live
PostgreSQL 16 and RizzDB (`row` and `column` storage) exposes subtle parsing, casting, 3VL,
constraint, DML, and `COPY` corner cases without maintaining brittle `.out` text diffs.

Build a clean live-differential `pg_regress` runner in `scripts/verify-pg-compat.py` and adopt /
adapt the first wave of upstream PostgreSQL regression files into a versioned directory
(e.g., `tests/pg_regress/`):

- **Types, scalars & expressions:** `boolean.sql`, `int8.sql`, `float8.sql`, `numeric.sql`,
  `text.sql`, `strings.sql`, `regex.sql`, `date.sql`, `timestamp.sql`, `json.sql`, `case.sql`,
  `expressions.sql`.
- **Constraints, DML, transactions & bulk load:** `constraints.sql`, `foreign_key.sql`,
  `insert.sql`, `insert_conflict.sql`, `update.sql`, `delete.sql`, `returning.sql`, `truncate.sql`,
  `transactions.sql`, `copy2.sql`.

Rules for adaptation, skip accounting, and compatibility tuning:
1. Strip PostgreSQL-only harness noise (`\getenv`, `\set`, `VACUUM`, `CREATE TABLESPACE`,
   `EXPLAIN` plan-text checks) and annotate every omitted or skipped block/file with a structured,
   machine-checked tag: `-- @skip[non-goal:<reason>]` (e.g., `plpgsql`, `trigger`, `inherits`,
   `domain`, `oid`, `cursor`, `advisory-lock`, `rules`, `tablespace`) or `-- @skip[planned:ISS-XXXX]`
   (for features tracked in `MS-0023` or filed as follow-up issues).
2. For every discrepancy uncovered within RizzDB's supported scope (for example: PostgreSQL
   `bool` input literals `'t'/'f'/'y'/'yes'/'n'/'no'/'on'/'off'/'1'/'0'`, numeric/string/date
   casts, `CHECK`/`UNIQUE`/`FK`/`ON CONFLICT`/`RETURNING`/`COPY` edge cases, and `SQLSTATE` parity),
   **fix RizzDB** rather than skipping the test.
3. Run the adapted table-backed suites across both `row` and `column` layouts, enforcing 0
   failures against pinned PostgreSQL 16 and reporting per-file passed/skipped counts.

## Tests

- Unit tests in `scripts/tests/verify_pg_compat_test.py` for the `.sql` statement splitter,
  `@skip[...]` annotation parser/validator (rejecting untagged or unknown-reason skips), and
  ordered vs. unordered differential comparison.
- Rust regression tests for every engine/SQL fix landed while bringing the adapted `pg_regress`
  files to 0 failures.
- Live `scripts/verify-pg-compat.py --expect-pg-major 16` (and hosted `nightly.yml` `pg-compat`)
  passing with 0 failures across all adopted files.
