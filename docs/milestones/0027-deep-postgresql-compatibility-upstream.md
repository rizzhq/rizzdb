---
id: MS-0027
title: "Deep PostgreSQL compatibility, upstream regression suites, and transactional correctness"
status: done
created: 2026-12-12
closed: 2026-12-12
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

## Outcome

All 10 `MS-0027` issues (`ISS-f3ny`, `ISS-rqyp`, `ISS-4zqk`, `ISS-fdw8`, `ISS-xeye`, `ISS-2e9h`,
`ISS-4erv`, `ISS-5ada`, `ISS-ygg4`, `ISS-pajv`) are **`done`** and verified across both `row` and
`column` storage layouts, with all four exit criteria (`E1`–`E4`) met:

### Delivered issues & commits

- **`ISS-f3ny` (`99ea611`):** Atomic implicit transaction wrapping across multi-statement `pgwire`
  Simple Query batches and Extended Query pipelines up to end-of-query / `Sync` (closing Astra's
  P0 partial-write durability finding).
- **`ISS-rqyp` (`3c8da88`):** Preserved case-sensitive identity for double-quoted savepoint names
  (`"S"` vs `"s"`) while folding unquoted names once at parse time across `SAVEPOINT`, `RELEASE`,
  and `ROLLBACK TO`.
- **`ISS-4zqk` (`f33fe32`, `45250d0`, `01fcfd4`):** Exact PostgreSQL `select_div_scale` `DECIMAL`
  division precision, half-away-from-zero assignment scale rounding, exact `NUMERIC` return from
  `AVG(numeric)` across engine, `rizzdb-model` reference oracle, and diff tests; documented in
  `docs/postgresql-compatibility.md` and `ADR-0026` amendment.
- **`ISS-fdw8` (`852e3c1`):** Reject mixed DML + DDL or DDL with active savepoints inside explicit
  `BEGIN` blocks with `25001` before committing anything, while keeping clean DDL-only ORM
  migration transactions working (`ADR-0058` amendment).
- **`ISS-xeye` (`1a4934f`, `45250d0`):** Pinned PostgreSQL 16 in `scripts/verify-pg-compat.py`
  (`--expect-pg-major 16`, live `server_version_num` check + JSON version metadata) and
  `.github/workflows/nightly.yml` (`ubuntu-24.04`), added Astra's independent-reader post-error and
  concurrent `UNIQUE`-`UPDATE` vs. child-`COPY` FK checks, expanded `scripts/verify-orm-compat.py`
  to 32 upstream `sqlalchemy.testing.suite` classes, and wired `orm-compat` into `nightly.yml`.
- **`ISS-2e9h` (`f7b95e4`):** Built live PG 16 differential `pg_regress` runner with machine-checked
  `@skip[non-goal:* | planned:ISS-XXXX]` manifest and adopted 22 adapted upstream PG scalar,
  expression, DML, and constraint suites across `row` & `column`, fixing every uncovered in-scope
  bug (full PG boolean input parsing, typed literals, `TRIM(... FROM ...)`, `SUBSTRING(... FROM ...
  FOR ...)`, `LIKE` default backslash escape, `Float64 -> Int64` round-to-even, `22003`/`22007`/
  `22008`/`2201E`/`2201F` SQLSTATEs, lazy regex quantifiers, math/string functions, table-level PK
  `NOT NULL`).
- **`ISS-4erv` (`1aaa80a`):** Added `-- @include` shared fixtures + 9 adapted `pg_regress` query
  suites (`select`, `select_distinct`, `select_having`, `limit`, `aggregates`, `join`, `subselect`,
  `union`, `with`), fixed complex `INNER JOIN ... ON` arithmetic/function residuals, and built
  `scripts/pg_isolation_runner.py` with 7 adapted `tests/pg_isolation/*.spec` concurrent specs.
- **`ISS-5ada` (`e8a6b02`):** Added SQLancer NoREC, DQE (`UPDATE`/`DELETE` with independent-reader
  verification), 3-table `JOIN`/`HAVING`/`DISTINCT` TLP, and a schema-aware `pgwire` SQLsmith AST
  fuzzer; immediately caught and fixed two real engine bugs (false `ambiguous ORDER BY` on
  duplicate projected columns and a real server panic in `exec::emit` on `SELECT a, a` over
  identity-ordered scans).
- **`ISS-ygg4` (`5f952b8`):** Completed Kleppmann's Hermitage SI suite (`G0`, `G1a`, `G1b`, `G1c`,
  `OTV`, `PMP`, `P4`, `G-single`, `G-SIa`, `G-SIb`, plus documented `G2-item`/`G2` SI boundary)
  and added an Elle-style black-box `list-append` Adya `{ww, wr, rw}` SI cycle checker over
  concurrent `pgwire` sessions with secondary indexes, FKs, `ON CONFLICT`, `SAVEPOINT`s, rollbacks,
  and a mid-workload `SIGKILL` + restart recovery wave.
- **`ISS-pajv` (`78e96c2`):** Extended `sqllogictest` runner (`onlyif`/`skipif postgresql`, `halt`,
  `hash-threshold` MD5, `valuesort`, `statement error`), integrated 3 curated external corpora
  (official SQLite `sqllogictest` PG dialect, Apache DataFusion `pg_compat`, DuckDB Rigger
  regressions) + diff-tier randomized `slt_corpus` (which caught and fixed a real `ResultSet::new`
  panic on `GROUP BY ... HAVING` with harmonized `AVG(numeric)` in `join.rs` and `vec_expr.rs`),
  added Tiny TPC-H differential suite (`80/80` vs. PG 16), shipped repeatable
  `scripts/pg_pci_scorecard.py`, synced `docs/postgresql-compatibility.md`, and filed prioritized
  follow-ups `ISS-6bgk` (`SERIAL`/sequences, `UUID`, `TIMESTAMPTZ`, `COPY TO STDOUT`,
  `CREATE SCHEMA`) and `ISS-hdcn` (PG 18 reference target + `server_version`/`pg_catalog` bump).

### Verification evidence (E2, E3, E4)

- **Hosted `nightly.yml` matrix on final code commit `01fcfd4` ([run 49005508579](https://github.com/rizzhq/rizzdb/actions/runs/49005508579)):**
  **9 / 9 jobs green** — `full` (13m54s, incl. `release-checked` workspace nextest, doctests,
  `clippy --release`, `loom`, `shuttle`, rustdoc, `--no-default-features`, bench-plain),
  `differentials` (4m16s), `storage-column` (8m4s), `lsm-tiny` (10m24s), `fuzz-smoke` (5m55s),
  `pg-drivers` (52s), `macos-smoke` (1m7s), **`pg-compat`** (1m0s), and **`orm-compat`** (1m4s).
- **Live PostgreSQL 16.16 differential gate (`pg-compat`, `major=16, server_version_num=160016`):**
  **3,248 passed, 0 failed** (hosted: 20.9 s; local: 51.3 s) across `pg-regress` (2,684 across 32
  files in `row` & `column`, incl. Tiny TPC-H 80/80), `tlp-4way` (330), `isolation` (119 across
  Hermitage + Elle + 7 `pg_isolation/*.spec` files), `pgwire` (35), and `sqlsmith` (80).
- **Live ORM compatibility gate (`orm-compat`, `--require-all`):** **322 passed, 51 categorized
  skips, 0 failed** (SQLAlchemy upstream 284 across 32 classes, SQLAlchemy ORM 9, Drizzle 9,
  `sqlx` 6, `psql` 9, `psycopg` 5).
- **Machine-checked skip manifest:** **32** `tests/pg_regress/*.sql` files + **7**
  `tests/pg_isolation/*.spec` files, **107** structured `@skip[...]` annotations (`76`
  `non-goal:*`, `31` `planned:ISS-XXXX`, 0 untagged), synced with
  [docs/postgresql-compatibility.md](../postgresql-compatibility.md).

### PostgreSQL Compatibility Index (PCI) Scorecard — **81.5%**

Generated by `scripts/pg_pci_scorecard.py --markdown` (62 evaluated items: **49** full, **3**
partial, **10** unsupported / non-goal / planned):

| Cat | Category | Score | Full | Partial | Unsupported |
| --- | --- | ---: | ---: | ---: | ---: |
| C1 | Data Types & Domains | 83.3% | 5 | 0 | 1 |
| C2 | Expressions, Operators & Functions | 91.7% | 5 | 1 | 0 |
| C3 | DDL & Schema Management | 70.0% | 3 | 1 | 1 |
| C4 | Constraints & Integrity | 80.0% | 4 | 0 | 1 |
| C5 | DML, Upsert & Bulk Load | 85.7% | 6 | 0 | 1 |
| C6 | Queries, Joins, CTEs & Subqueries | 80.0% | 4 | 0 | 1 |
| C7 | Aggregation, Grouping & Set Operations | 80.0% | 4 | 0 | 1 |
| C8 | Transactions, MVCC & Savepoints | 80.0% | 4 | 0 | 1 |
| C9 | Wire Protocol (pgwire), Poolers & Auth | 80.0% | 4 | 0 | 1 |
| C10 | System Catalogs & Introspection | 90.0% | 4 | 1 | 0 |
| C11 | Indexes & Storage Capabilities | 75.0% | 3 | 0 | 1 |
| C12 | Ecosystem ORMs, Drivers & Procedural | 75.0% | 3 | 0 | 1 |

## Retrospective

- **What went well:**
  - Adopting upstream PostgreSQL `pg_regress` + `pg_isolation`, schema-aware `SQLsmith` AST
    fuzzing, Elle black-box SI cycle checking, and randomized `sqllogictest` sweeps immediately
    paid for themselves by catching real engine panics (`exec::emit` on duplicate projected columns
    and `LogicalPlan::Project`/`vec_expr` `AVG(numeric)` decimal scale harmonization) as well as
    dozens of subtle PG compatibility mismatches.
  - Enforcing a full `nightly.yml` run before moving `MS-0027` to `in-review` caught two real
    hosted-CI gaps that local `--fast` runs did not execute: `rizzdb-model`'s stale `Float64`
    oracle for `AVG(Decimal)` (plus one stale assertion in `tests/diff/query.rs`) and `ubuntu-latest`
    (Ubuntu 26.04) no longer shipping `postgresql-16`.
- **What to improve next:**
  - Whenever an issue changes a query return type (`ISS-4zqk`), run `cargo nextest run -p rizzdb-model`
    and `cargo nextest run -p rizzdb-query --test diff` before closing so model-oracle drift is
    caught in the originating issue rather than at milestone closeout.
  - Move the pinned live differential reference forward to PostgreSQL 18 alongside bumping
    advertised `server_version` / `pg_catalog` (`ISS-hdcn`) so `pg-compat` runs natively on
    `ubuntu-latest` without needing `ubuntu-24.04`.

