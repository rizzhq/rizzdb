---
id: ISS-xeye
title: "Pin PostgreSQL 16 major version in verify-pg-compat.py, add independent-reader state checks, and wire expanded ORM compat into nightly CI"
status: planned
priority: P1
milestone: MS-0027
depends: [ISS-f3ny, ISS-rqyp, ISS-4zqk, ISS-fdw8]
created: 2026-12-12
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

## Tests

- Unit tests in `scripts/tests/verify_pg_compat_test.py` covering `--expect-pg-major`, major-version
  mismatch exit failure, and `pg_version`/`pg_major` JSON output.
- Live `python3 scripts/verify-pg-compat.py --expect-pg-major 16` passing with 0 failures.
- Live `python3 scripts/verify-orm-compat.py` passing with 0 failures and expanded
  `sqlalchemy-upstream` pass count.
- `scripts/check-scripts.py` green and hosted `nightly.yml` (`pg-compat` + `orm-compat`) green.
