---
id: ISS-wvtt
title: "Push CI checks the cfg-gated builds and a short pg-compat and orm-compat smoke"
status: done
priority: P1
milestone: MS-0037
depends: []
created: 2026-12-15
closed: 2026-12-15
---

# ISS-wvtt — Push CI checks the cfg-gated builds and a short pg-compat and orm-compat smoke

## Goal

During MS-0032, three regressions passed every local and push-CI check and were found only by
`nightly.yml`, one to two runs later: the `--cfg loom` build of `rizzdb-txn` broke when
`CatalogEntry.def` became `Arc<TableDef>`; decimal products returned wrong scales in the
`pg-compat` TPC-H queries; and a portal shape check failed four SQLAlchemy numeric tests in
`orm-compat`. Earlier, the `rizzdb-sqlbench` bin test `query_memory_limit_enforces_pool_cap_during_plan_execution`
also ran only in nightly. When this closes, push `ci.yml` (and `scripts/check-closeout.py
--pre-push`) runs `cargo check --cfg loom` and `--cfg shuttle` of their crates, the
`rizzdb-bench` bin-target unit tests, and a short `pg-compat` and `orm-compat` smoke, within the
push time budget.

## Behavior

- `ci.yml` `fast` also runs the `rizzdb-bench` bin-target unit tests (`cargo nextest run -p
  rizzdb-bench --bins --profile ci --ignore-default-filter`).
- New `ci.yml` job `cfg-checks`: `cargo check --lib --profile test` of `rizzdb-log`, `rizzdb-txn`,
  `rizzdb-lsm`, `rizzdb-index` under `--cfg loom` and of `rizzdb-txn` under `--cfg shuttle`, in
  the target directories the nightly tests use.
- New `ci.yml` job `compat-smoke`: `scripts/compat-smoke.py --require` builds the debug server and
  runs `verify-pg-compat.py --suite pg-regress --suite pgwire` against PostgreSQL 19 and
  `verify-orm-compat.py --only sqlalchemy-upstream,sqlalchemy-orm,psycopg`.
- `scripts/check-closeout.py --pre-push` runs the same steps; the smoke skips with a message
  naming what is missing (PostgreSQL 19, the Python clients, a non-root user) unless `--require`.

## Tests

- `scripts/tests/check_closeout_test.py`: the pre-push labels, the loom/shuttle flags, and every
  pre-push command present in `ci.yml`.
- `scripts/tests/compat_smoke_test.py`: prerequisites, skip versus `--require`, the commands.

## Outcome

Push CI now runs everything that used to reach only `nightly.yml` in the four MS-0032 cases:
the loom and shuttle builds are type-checked (the `--cfg loom` build of `rizzdb-txn` that broke
on `Arc<TableDef>` is a compile error there), the `rizzdb-sqlbench` bin test
`query_memory_limit_enforces_pool_cap_during_plan_execution` runs with the other bench bin tests
(5 tests, about 10 s with their build), and the compat smoke runs the full `pg-regress` suite
(TPC-H decimal scales included) and `pgwire` against PostgreSQL 19 and the SQLAlchemy upstream
and ORM suites (the numeric round-trips) and psycopg. Measured locally: the loom and shuttle
checks about 25 s each from a warm cache, the smoke about 15 s after the server build (pg-regress
2,848 checks and pgwire 35 pass on PostgreSQL 19; SQLAlchemy 284 + 9, psycopg 5). The checks
and the smoke are parallel jobs, so the `fast` job's 10-minute budget only gains the bench bin
tests. TLP/4-way, isolation, SQLsmith, Drizzle, sqlx and psql stay nightly.
