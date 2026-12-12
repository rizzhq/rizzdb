---
id: MS-0027
title: "Deep PostgreSQL compatibility, upstream regression suites, and transactional correctness"
status: planned
created: 2026-12-12
---

# MS-0027 — Deep PostgreSQL compatibility, upstream regression suites, and transactional correctness

## Goal

Close every transactional, semantic, and release-evidence gap surfaced by Astra's independent
post-`MS-0026` assessment ([2026-12-12-astra.md](../reviews/2026-12-12-astra.md), `ISS-1h6c`) and
move RizzDB from hand-curated smoke checks to deep, systematic verification against PostgreSQL's
own upstream test suites and the broader database correctness ecosystem:

**P0 transactional & protocol integrity (from Astra's 2026-12-12 assessment):**
- **Implicit transaction atomicity (`ISS-f3ny`):** keep multi-statement `pgwire` Simple Query
  batches and Extended Query pipelines atomic up to the end-of-query / `Sync` boundary so failed
  batches never leave durable partial writes visible to independent readers.
- **Case-sensitive quoted savepoint identity (`ISS-rqyp`):** fold unquoted savepoint names once at
  parse time while preserving the case of quoted names across `SAVEPOINT`, `RELEASE`, and
  `ROLLBACK TO`.

**P1 PostgreSQL semantic alignment & verification-gate rigor:**
- **Exact `DECIMAL` / `NUMERIC` semantics (`ISS-4zqk`):** eliminate per-line rounding drift on
  intermediate decimal division (`(unit / 3) * 30000`), match PostgreSQL half-away-from-zero scale
  rounding on target-column assignment (`1.005` into `NUMERIC(18,2)` → `1.01`), return exact
  `NUMERIC` from `AVG(numeric)` instead of lossy `FLOAT8`, and document decimal rules with examples
  in `docs/postgresql-compatibility.md`.
- **Safe mixed DML + DDL inside explicit `BEGIN` (`ISS-fdw8`):** prevent a failed or mixed DDL
  statement inside an explicit `BEGIN ... COMMIT` transaction from silently committing preceding
  DML, while preserving ORM DDL-only migrations (`BEGIN; CREATE TABLE ...; COMMIT;`).
- **Pinned PG 16 gate, independent-reader checks & expanded nightly ORM suite (`ISS-xeye`):** pin
  PostgreSQL 16 in `scripts/verify-pg-compat.py` and `.github/workflows/nightly.yml` (asserting live
  `server_version_num` major before counting passes and recording version metadata in JSON), add
  Astra's independent-connection post-error/rollback/restart and concurrent `UNIQUE`-`UPDATE` vs.
  child-`COPY` FK checks, audit and expand `scripts/verify-orm-compat.py` (removing obsolete
  PK-less table skips after `ADR-0059` and enabling additional upstream `sqlalchemy.testing.suite`
  classes), and wire `verify-orm-compat.py` into `nightly.yml`.

**P1 upstream PostgreSQL regression & isolation suites (with explicit skip accounting):**
- **PostgreSQL `pg_regress` — scalars, expressions, DML & constraints (`ISS-2e9h`):** adopt and
  adapt core test files from `refs/postgres/src/test/regress/sql/` (`boolean`, `int8`, `float8`,
  `numeric`, `text`, `strings`, `regex`, `date`, `timestamp`, `json`, `case`, `expressions`,
  `constraints`, `foreign_key`, `insert`, `insert_conflict`, `update`, `delete`, `returning`,
  `truncate`, `transactions`, `copy2`) under a live PG 16 differential runner across `row` and
  `column` storage, fixing every in-scope compatibility gap and recording every skip with a
  machine-checked reason (`non-goal:*` or `planned:ISS-XXXX`).
- **PostgreSQL `pg_regress` — queries & `pg_isolation` concurrent specs (`ISS-4erv`):** adopt and
  adapt query regression suites (`select`, `select_distinct`, `select_having`, `limit`,
  `aggregates`, `join`, `subselect`, `union`, `with`) and build an `isolationtester`-style
  permutation runner for applicable concurrent specs from `refs/postgres/src/test/isolation/specs/`
  (`fk-*`, `insert-conflict-*`, `delete-abort-savept*`, `horizons`), fixing all in-scope gaps.

**P1/P2 deep correctness oracles & external SQL corpora:**
- **Expanded SQLancer oracles & `pgwire` SQLsmith-style AST fuzzer (`ISS-5ada`):** add NoREC,
  DQE (`UPDATE`/`DELETE` predicate equivalence vs. `SELECT` and PostgreSQL 16), and multi-table
  `JOIN`/`HAVING`/`DISTINCT` TLP to the randomized differential harness, plus a time-bounded
  schema-aware PostgreSQL AST query fuzzer over `pgwire`.
- **Full Hermitage + Elle-style black-box SI cycle checker (`ISS-ygg4`):** complete Martin
  Kleppmann's Hermitage suite (`G0`, `G1a`, `G1b`, `G1c`, `OTV`, `PMP`, `P4`, `G-single`, `G-SIa`,
  `G-SIb`, documented `G2-item`/`G2`) and add an end-to-end Elle-style black-box Snapshot Isolation
  dependency-graph cycle checker running real concurrent sessions over `pgwire` across `row` and
  `column` tables with secondary indexes, FKs, `ON CONFLICT`, `SAVEPOINT`s, and crash/restart.
- **External SQL corpora & PCI compatibility scorecard (`ISS-pajv`):** extend the `sqllogictest`
  runner with `onlyif postgresql` / `skipif postgresql` directives and integrate curated high-signal
  subsets from the official SQLite `sqllogictest` corpus (PostgreSQL dialect),
  `refs/datafusion/.../pg_compat/`, `refs/duckdb/test/issues/rigger/`, tiny TPC-H (`SF=0.01`)
  differential checks against PG 16, and a repeatable PostgreSQL Compatibility Index (PCI)
  scorecard report.

## Exit criteria

*(Proposed — to be confirmed with the user before activating `MS-0027`.)*

1. **E1 — All 10 milestone issues done:** `ISS-f3ny`, `ISS-rqyp`, `ISS-4zqk`, `ISS-fdw8`,
   `ISS-xeye`, `ISS-2e9h`, `ISS-4erv`, `ISS-5ada`, `ISS-ygg4`, and `ISS-pajv` are `done`, with
   both `row` and `column` regression tests and zero unresolved in-scope discrepancies.
2. **E2 — Pinned PostgreSQL 16 differential, isolation, and ORM gates green in CI:**
   - `scripts/verify-pg-compat.py --expect-pg-major 16` passes with **0 failures** locally and in
     hosted `nightly.yml` (`pg-compat`), reporting verified PG 16 version metadata in JSON,
     including the adapted `pg_regress` suites, `pg_isolation` specs, expanded NoREC/DQE/TLP
     oracles, full Hermitage suite, Elle-style SI cycle check, and Astra's independent-reader
     commit-state assertions.
   - `scripts/verify-orm-compat.py` runs in hosted `nightly.yml` with **0 failures** and every
     remaining skip explicitly justified (`non-goal:*` or `planned:ISS-XXXX`).
3. **E3 — Machine-checked skip manifest & PCI baseline:** every skipped block across `pg_regress`,
   `pg_isolation`, `verify-orm-compat.py`, and external SLT corpora carries an explicit `non-goal`
   or `planned:ISS-XXXX` classification synchronized with `docs/postgresql-compatibility.md`, and
   the repeatable PCI scorecard + external corpus pass counts are recorded in `## Outcome`.
4. **E4 — Green closeout & triage:** push CI passes on every commit, a full `nightly.yml` matrix
   run (including `pg-compat`, `orm-compat`, `pg-drivers`, `fuzz-smoke`, `differentials`, `full`,
   `lsm-tiny`, `storage-column`, and `macos-smoke`) passes on the milestone's final code commit,
   and open entries in [docs/suggestions.md](../suggestions.md) are triaged at milestone close.

## Protocol

- Verify each issue with `scripts/check-closeout.py --fast`, `scripts/check-scripts.py` (when
  touching `scripts/`), live `scripts/verify-pg-compat.py --expect-pg-major 16` /
  `scripts/verify-orm-compat.py`, targeted `tests/diff` / `loom` / `shuttle` checks as applicable,
  and `scripts/watch-ci.py` after push.
- Run an independent fresh-subagent code review on every issue touching concurrency, transaction
  boundaries, durability, or recovery (`ISS-f3ny`, `ISS-rqyp`, `ISS-fdw8`, and any engine MVCC
  fixes discovered under `ISS-2e9h`/`ISS-4erv`/`ISS-ygg4`).
- On the milestone's final code commit, run `gh workflow run nightly.yml` and require every matrix
  job green before moving `MS-0027` to `in-review`.

## Scope

- **In scope:** transactional/protocol correctness (`ISS-f3ny`, `ISS-rqyp`, `ISS-fdw8`), exact
  `DECIMAL` semantics (`ISS-4zqk`), live PostgreSQL 16 version pinning and nightly ORM CI
  (`ISS-xeye`), adopting/adapting upstream PostgreSQL `pg_regress` and `pg_isolation` tests and
  fixing in-scope compatibility gaps (`ISS-2e9h`, `ISS-4erv`), deeper generative/isolation/external
  correctness suites (`ISS-5ada`, `ISS-ygg4`, `ISS-pajv`), and documenting every intentional
  non-goal vs. planned gap.
- **Out of scope:** net-new SQL feature families already scoped to `MS-0023` (`RIGHT`/`FULL` joins,
  `VIEW`, `INTERSECT`/`EXCEPT`, `WITH RECURSIVE`, `WINDOW`, `array_agg`/`unnest`), post-v1
  PostgreSQL non-goals (`PL/pgSQL`, triggers, `.so` extensions, `INHERITS`, `VACUUM`/`ctid`,
  `LISTEN`/`NOTIFY`, `SELECT ... FOR UPDATE`), `pg_extensions_bench.py` benchmark methodology fixes
  (belong to `MS-0022`), and cross-version on-disk upgrade / PITR (belong to `MS-0025`). New SQL
  type/DDL feature requests uncovered by `pg_regress` or PCI (such as auto-incrementing `SERIAL`/
  `SEQUENCE`, `UUID`, `TIMESTAMPTZ`, `COPY TO STDOUT`, or `CREATE SCHEMA`) are filed as clean
  follow-up issues rather than silently expanding `MS-0027` unless explicitly promoted by the user.
