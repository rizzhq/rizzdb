---
id: ISS-0brb
title: "Old-versus-new engine differential oracle"
status: done
priority: P1
milestone: MS-0038
depends: []
created: 2026-12-15
adrs: [ADR-0041]
closed: 2026-12-15
---

# ISS-0brb — Old-versus-new engine differential oracle

## Goal

The new engine replaces the old one only when both return the same result for the same statement. Add a harness that runs the SLT corpora, the SQL differential generators and the PostgreSQL suites through both engines and reports any difference in rows, types or errors.

## Behavior

- **The new engine's crate.** `crates/rizzdb-exec` (ADR-0079; depends on `rizzdb-core`,
  `rizzdb-sql`, `rizzdb-txn`). Entry: `prepare(&BoundStatement) -> Result<Option<Prepared>>`,
  `None` while the statement's shape is not yet covered by a slice, and
  `Prepared::execute(&self, params, &Txn) -> Result<ResultSet>`. It starts with no shape
  covered; each slice adds shapes.
- **The differential.** Under `rizzdb-query`'s `testing` feature, at the entry points the
  type oracle (ADR-0084) already wraps, every row-returning `SELECT` is also bound once
  (`rizzdb_sql::bind`) and, when the new engine covers it, run through `rizzdb-exec` on the
  same snapshot with the same parameter values. A difference panics with the SQL and both
  results:
  - the old engine returned rows: the new one must return the same columns (names and types)
    and the same rows as a multiset;
  - the old engine failed: the new one must fail with an error of the same kind (the
    `rizzdb_core::Error` variant, which fixes the SQLSTATE);
  - the new engine failing where the old one did not, or the reverse, is a difference.
- **Coverage.** `RIZZDB_ENGINE_DIFF=strict` makes a statement the new engine does not cover a
  failure too (the switch runs the suites so, exit criterion 3); `RIZZDB_ENGINE_DIFF=off`
  turns the differential off. Counters of compared and uncovered statements are readable from
  tests.
- **PostgreSQL suites.** `rizzdb-server`'s `engine-diff` feature builds the server with the
  oracles on; `scripts/verify-pg-compat.py --engine-diff` builds and runs the suites with it.

## Tests

- `rizzdb-exec` unit tests of the entry with a test-only shape (`SELECT` of constants), so
  the hook has something to compare before slice 1: equal results pass, an injected wrong row,
  a wrong type and a wrong error kind are each reported.
- Every SQL test, SLT and differential runs under the differential (debug and release).
- `scripts/tests/verify_pg_compat_test.py`: `--engine-diff` builds with the feature.

## Outcome

- `crates/rizzdb-exec` exists with `prepare(&BoundStatement) -> Result<Option<Prepared>>`
  and `Prepared::execute(params)`. Its one covered shape is a `SELECT` of literals and
  parameters with no `FROM`. `execute` takes no `Txn` yet, and the crate does not depend on
  `rizzdb-txn`: nothing it covers reads storage. Slice 1 adds both.
- The differential is in `crates/rizzdb-query/src/sql/engine_diff.rs`. Under `testing` it
  wraps every SQL entry point the type oracle wraps, streaming included. Streamed results are
  collected up to 1 MiB; anything above that cap is not compared. Rows are compared as
  multisets and errors by `Error` variant. The modes are `RIZZDB_ENGINE_DIFF=off|strict`, and
  the counters are `COMPARED` / `UNCOVERED`. Unit tests check that equal results pass and that
  a wrong row, a wrong type, a wrong error kind and an error-versus-rows mismatch are each
  reported.
- `rizzdb-query` depends on `rizzdb-exec` only through `testing` until the switch (ADR-0041
  amended). The workspace DAG lint lists the crate.
- `rizzdb-server`'s `engine-diff` feature and `scripts/verify-pg-compat.py --engine-diff`
  exist. The latter builds a release server into `target/engine-diff`, and a unit test covers
  it. No local run against PostgreSQL 19, because the container has no PostgreSQL binaries.
- Verification: the workspace push suite passed 1,626/1,626 under the differential;
  `check-closeout.py --pre-push` passed 12/12, but compat smoke was skipped (no PostgreSQL);
  `--differentials` passed 356/356; `check-scripts` passed (shellcheck not run).
