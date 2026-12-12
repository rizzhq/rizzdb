---
id: ISS-xeye
title: "Pin PostgreSQL 16 major version in verify-pg-compat.py, add independent-reader state checks, and wire expanded ORM compat into nightly CI"
status: done
priority: P1
milestone: MS-0027
depends: [ISS-f3ny, ISS-rqyp, ISS-4zqk, ISS-fdw8]
created: 2026-12-12
closed: 2026-12-12
---

# ISS-xeye — Pin PostgreSQL 16 major version in verify-pg-compat.py, add independent-reader state checks, and wire expanded ORM compat into nightly CI

## Goal

Close three release-verification gaps identified by Astra's 2026-12-12 assessment
([2026-12-12-astra.md](../reviews/2026-12-12-astra.md), Sections 1, 3, and 4) and our audit of
`scripts/verify-orm-compat.py`:

1. **Pin and verify PostgreSQL major version (`verify-pg-compat.py` & `nightly.yml`):**
   - `nightly.yml` run `48927548369` actually ran `pg-compat` against **PostgreSQL 18.7** because
     `find_pg_bin()` auto-selects the newest `/usr/lib/postgresql/*/bin` on the runner.
   - Add `--expect-pg-major INT` to `scripts/verify-pg-compat.py`, verify live `SHOW
     server_version_num` before counting passes (failing fast on major mismatch), and record
     `pg_version` and `pg_major` in the JSON report.
   - Pin PostgreSQL 16 explicitly in `.github/workflows/nightly.yml` `pg-compat` (installing
     `postgresql-16` / passing `--pg-bin /usr/lib/postgresql/16/bin --expect-pg-major 16`), and
     optionally add a secondary latest-PG (e.g., PG 18) matrix entry or flag.
2. **Independent-reader committed-state & concurrent FK checks (`verify-pg-compat.py`):**
   - Add Astra's post-error / post-rollback independent-connection state checks to `pgwire` /
     `isolation`: Simple Query batch atomicity (`ISS-f3ny`), Extended Query pipeline atomicity vs.
     explicit `Sync` boundary (`ISS-f3ny`), quoted vs. unquoted `SAVEPOINT` case sensitivity
     (`ISS-rqyp`), mixed/failed DDL in `BEGIN` (`ISS-fdw8`), and line-item decimal rounding +
     `AVG(numeric)` (`ISS-4zqk`).
   - Fold Astra's Section 3 concurrent FK scenario into `isolation`: parent `UPDATE` on a secondary
     `UNIQUE` key vs. concurrent child `COPY` referencing the old value across `RESTRICT`,
     `CASCADE`, and `SET NULL` on both `row` and `column` tables, plus savepoint-rollback and
     unrelated-key non-abort controls.
3. **Audit skips, expand `sqlalchemy.testing.suite`, and wire `verify-orm-compat.py` into `nightly.yml`:**
   - Remove the 2 obsolete PK-less table deselects (`test_render_literal_bool`, `test_literal`)
     that predate `ADR-0059`.
   - Audit all remaining upstream `sqlalchemy.testing.suite` classes (`NumericTest`, `StringTest`,
     `JSONTest`, `BinaryTest`, `ReturningTest`, `HasTableTest`, `QuotedNameArgumentTest`,
     `DifficultParametersTest`, `BindsTest`, `InsertBehaviorTest`, `ComponentReflectionTest`, etc.):
     enable every compatible class, fix minor in-scope dialect/wire gaps uncovered, and document
     every remaining deselected/skipped test with an explicit reason (`non-goal:*` or
     `planned:ISS-XXXX`).
   - Add an `orm-compat` job to `.github/workflows/nightly.yml` so ORM regressions cannot slip
     through silently.

## Behavior

- **`scripts/verify-pg-compat.py`:**
  - Added `--expect-pg-major INT` and helpers `parse_pg_major` / `check_expected_pg_major`. Queries
    `SELECT version()` and `SHOW server_version_num` against the live PostgreSQL instance before
    running any suite, failing fast with exit code `2` on major-version mismatch, and records
    `pg_version`, `pg_version_num`, and `pg_major` in the `--json` report.
  - Added independent-reader committed-state differential checks across `row` and `column` tables
    in `pgwire` covering Simple Query batch atomicity, Extended Query pipeline atomicity vs.
    `Sync`, quoted vs. unquoted `SAVEPOINT` case sensitivity, mixed/failed DDL in explicit `BEGIN`,
    and line-item `DECIMAL` division precision, assignment rounding, and exact `AVG(numeric)`.
  - Added Astra Section 3 concurrent parent `UNIQUE`-key `UPDATE` vs. child `COPY FROM STDIN`
    foreign-key checks across `RESTRICT`, `CASCADE`, and `SET NULL` on `row` and `column` tables
    (both commit orders plus savepoint-rollback and unrelated-key controls) to `isolation`.
- **`scripts/verify-orm-compat.py` & engine wire fixes:**
  - Fixed two upstream `NumericTest` gaps uncovered during the SQLAlchemy suite audit: bounded
    scientific-notation (`e`/`E[+-]?digits`) parsing in `Decimal` (`crates/rizzdb-core/src/types.rs`)
    and propagating client-declared `Parse` parameter OIDs into `Describe` type inference
    (`describe_stmt_with_hints` in `rizzdb-sql` / `rizzdb-query` / `rizzdb-server`).
  - Removed the 2 obsolete PK-less deselects (`test_render_literal_bool`, `test_literal`),
    expanded `sqlalchemy-upstream` from 13 to 32 classes (~300+ passing tests), documented every
    remaining deselected test with an explicit `planned:*` or `non-goal:*` reason, and added
    `--require-all` so CI fails if any suite is skipped for missing dependencies.
- **`.github/workflows/nightly.yml`:**
  - Pinned `pg-compat` to `postgresql-16` with `--pg-bin /usr/lib/postgresql/16/bin --expect-pg-major 16`.
  - Added an `orm-compat` job running `scripts/verify-orm-compat.py --require-all`.

## Tests

- Unit tests in `scripts/tests/verify_pg_compat_test.py` covering `--expect-pg-major`, major-version
  mismatch exit failure, and `pg_version`/`pg_major` JSON output.
- Live `python3 scripts/verify-pg-compat.py --expect-pg-major 16` passing with 0 failures.
- Live `python3 scripts/verify-orm-compat.py` passing with 0 failures and expanded
  `sqlalchemy-upstream` pass count.
- `scripts/check-scripts.py` green and hosted `nightly.yml` (`pg-compat` + `orm-compat`) green.

## Outcome

- Added `--expect-pg-major`, `parse_pg_major`, and `check_expected_pg_major` to
  `scripts/verify-pg-compat.py`, querying live `SHOW server_version_num` before running any suite
  (failing fast with exit code `2` on major-version mismatch) and recording `pg_version`,
  `pg_version_num`, and `pg_major` in `--json` output.
- Added independent-reader committed-state checks across `row` and `column` tables to `pgwire`
  (Simple Query batch atomicity, Extended Query pipeline atomicity vs. `Sync`, quoted vs. unquoted
  `SAVEPOINT` case sensitivity, mixed/failed DDL in explicit `BEGIN`, and line-item `DECIMAL`
  division precision, scale rounding, and exact `AVG(numeric)`) plus Astra Section 3 concurrent
  parent `UNIQUE`-key `UPDATE` vs. child `COPY FROM STDIN` FK checks (`RESTRICT`, `CASCADE`,
  `SET NULL`, plus savepoint-rollback and unrelated-key controls) to `isolation`.
- Audited upstream `sqlalchemy.testing.suite`, fixed two real dialect/wire gaps uncovered by
  `NumericTest` (scientific-notation `Decimal` text parsing in `crates/rizzdb-core/src/types.rs`
  and client-declared `Parse` OID propagation into `Describe` in `rizzdb-sql`/`rizzdb-query`/
  `rizzdb-server`), removed the 2 obsolete PK-less deselects, expanded `sqlalchemy-upstream` from
  13 to 32 classes (111 → 284 passed), documented every remaining deselect with `planned:*` /
  `non-goal:*`, and added `--require-all` to `scripts/verify-orm-compat.py`.
- Pinned `.github/workflows/nightly.yml` `pg-compat` to `postgresql-16` with
  `--pg-bin /usr/lib/postgresql/16/bin --expect-pg-major 16` and added an `orm-compat` nightly job
  running `scripts/verify-orm-compat.py --require-all`.
- Verified with `scripts/check-closeout.py --fast` (1461/1461 passed), `scripts/check-scripts.py`
  (49 Python files + 20 test suites including `verify_pg_compat_test.py`),
  `scripts/verify-pg-compat.py --expect-pg-major 16` (403/403 passed against PG 16.16), and
  `scripts/verify-orm-compat.py --require-all` (322/322 passed).

