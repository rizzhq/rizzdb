---
id: ISS-2e9h
title: "Adopt and adapt PostgreSQL pg_regress scalar, expression, DML, and constraint suites as a live differential gate"
status: done
priority: P1
milestone: MS-0027
depends: [ISS-4zqk, ISS-xeye]
created: 2026-12-12
closed: 2026-12-12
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

## Outcome

- Built the live-differential PostgreSQL `pg_regress` runner in `scripts/pg_regress_runner.py`
  and wired it into `scripts/verify-pg-compat.py` (`--pg-regress-file` filter, per-file
  passed/skipped/failed console summary, JSON `pg_regress_files` manifest, automatic `row` +
  `column` layout execution, and strict machine-checked `-- @skip[non-goal:<reason>|planned:ISS-XXXX]`
  validation against `docs/issues/`).
- Adopted and adapted all 22 wave-1 upstream PostgreSQL regression files under
  `tests/pg_regress/` (`boolean.sql`, `int8.sql`, `float8.sql`, `numeric.sql`, `text.sql`,
  `strings.sql`, `regex.sql`, `date.sql`, `timestamp.sql`, `json.sql`, `case.sql`,
  `expressions.sql`, `constraints.sql`, `foreign_key.sql`, `insert.sql`, `insert_conflict.sql`,
  `update.sql`, `delete.sql`, `returning.sql`, `truncate.sql`, `transactions.sql`, `copy2.sql`),
  running across both `row` and `column` layouts with 0 failures against PostgreSQL 16.16.
- Fixed every in-scope PostgreSQL compatibility discrepancy uncovered by the live differential run:
  - PostgreSQL `bool` input parsing (`t/tr/tru/true`, `y/ye/yes`, `on`, `1`, `f/fa/fal/fals/false`,
    `n/no`, `of/off`, `0`) in `DataType::parse_pg_bool`, wired into `BOOL '...'` / `BOOLEAN '...'`
    typed literals, `CAST(... AS BOOLEAN)`, `parse_assignment_value`, and `COPY FROM STDIN`.
  - Typed literals (`BOOL`, `BOOLEAN`, `NUMERIC`, `TEXT`), `IS [NOT] UNKNOWN`, SQL-standard
    `TRIM([LEADING|TRAILING|BOTH] [chars] FROM expr)` and `SUBSTRING(expr FROM start [FOR len])`,
    table-level `PRIMARY KEY (...)` automatically marking PK columns `NOT NULL`, and PostgreSQL's
    default backslash escape on `LIKE`/`ILIKE`.
  - `Float64 -> Int64` round-to-even (`round_ties_even`) with `22003` overflow checks,
    `Text -> Int64` overflow returning `22003`, `CONCAT`/`CONCAT_WS` boolean formatting (`t`/`f`),
    non-greedy regex quantifiers (`*?`, `+?`, `??`), and standard scalar functions
    (`CHARACTER_LENGTH`, `OCTET_LENGTH`, `STRPOS`, `REPEAT`, `LEFT`, `RIGHT`, `REVERSE`,
    `REPLACE`, `CONCAT_WS`, `GREATEST`, `LEAST`, `SQRT`, `POWER`/`POW`, `EXP`, `LN`).
  - Exact PostgreSQL Class 22 SQLSTATE parity for `22007` (`InvalidDatetimeFormat`), `22008`
    (`DatetimeFieldOverflow`), `2201E` (`InvalidArgumentForLogarithm`), and `2201F`
    (`InvalidArgumentForPower`).
- Verified with `scripts/check-closeout.py --fast` (1463/1463 passed), `scripts/check-scripts.py`
  (50 Python files + 20 test suites including `PgRegressRunnerTest` + shellcheck), and live
  `scripts/verify-pg-compat.py --expect-pg-major 16` (**1,997 passed, 0 failed**, including 1,738
  `pg-regress` checks across all 22 adapted files in `row` and `column`).

