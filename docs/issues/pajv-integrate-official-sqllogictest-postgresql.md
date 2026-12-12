---
id: ISS-pajv
title: "Integrate official sqllogictest (PostgreSQL dialect), DataFusion pg_compat, DuckDB Rigger corpus, and PCI compatibility scorecard"
status: done
priority: P2
milestone: MS-0027
depends: [ISS-2e9h]
created: 2026-12-12
closed: 2026-12-12
---

# ISS-pajv — Integrate official sqllogictest (PostgreSQL dialect), DataFusion pg_compat, DuckDB Rigger corpus, and PCI compatibility scorecard

## Goal

Our in-tree `sqllogictest` corpus (`crates/rizzdb-query/tests/slt/`) currently totals only 370
lines across four hand-written files. Broaden SQL correctness and PostgreSQL compatibility coverage
using proven external corpora and an objective compatibility benchmark:

1. **Extend RizzDB's `sqllogictest` runner (`crates/rizzdb-query/tests/`):**
   - Support standard `onlyif postgresql` / `skipif postgresql`, `halt`, `hash-threshold`,
     `valuesort`, and `statement error` directives across `Reference`, `Lsm`, and `Column` storage
     (placing fast curated cases in `tests/fast/` within the `< 1 s` CI budget and larger sweeps in
     `tests/diff/` for `nightly.yml`).
2. **Integrate curated external SQL corpora (respecting licenses and attributions):**
   - **Official SQLite `sqllogictest` (`onlyif postgresql` subset, public domain):** curated
     high-signal suites covering `evidence/`, `select1–5`, `random/expr`, `random/groupby`, and
     `random/aggregates` (probing deep 3VL, compound predicates, joins, `DISTINCT`, and
     aggregates).
   - **Apache DataFusion `pg_compat` (`refs/datafusion/datafusion/sqllogictest/test_files/pg_compat/`,
     Apache-2.0):** adapted PostgreSQL null, type coercion, union, and type-compatibility `.slt`
     files for supported types.
   - **DuckDB SQLancer/Rigger regressions (`refs/duckdb/test/issues/rigger/`, MIT):** curated
     minimized logic-bug reproducers applicable to RizzDB's SQL subset.
   - **Tiny TPC-H (`SF=0.01`) differential subset** against live PostgreSQL 16 for supported
     analytical queries (multi-way joins, `GROUP BY`, `HAVING`, `ORDER BY`, `DECIMAL` precision)
     across `row` and `column` storage.
3. **PostgreSQL Compatibility Index (PCI) / Scorecard evaluation:**
   - Add a repeatable script/mode evaluating RizzDB against the 12-category PostgreSQL
     Compatibility Index methodology (`postgres-compatibility-index`), recording exact full /
     partial / unsupported scores, syncing any newly discovered gaps into
     `docs/postgresql-compatibility.md`, and filing prioritized follow-up issues for desirable
     missing PostgreSQL features (e.g. `SERIAL` sequences, `UUID`, `TIMESTAMPTZ`, `COPY TO STDOUT`,
     `CREATE SCHEMA`).

Fix all in-scope SQL correctness bugs uncovered by these corpora.

## Tests

- Unit tests for the extended `sqllogictest` directive parser (`onlyif`/`skipif`/`valuesort`/
  `hash-threshold`).
- `cargo nextest run -p rizzdb-query` (fast tier within `< 1 s` budget + `tests/diff/` full
  corpus across `Reference`, `Lsm`, and `Column` storage).
- Repeatable PCI scorecard & tiny TPC-H differential run passing with 0 unexpected failures and
  exact scores recorded in `## Outcome`.

## Outcome

- **Extended `sqllogictest` runner (`crates/rizzdb-query/tests/fast/sqllogictest.rs`):** added full
  support for `onlyif postgresql|postgres|rizzdb`, `skipif postgresql|postgres|rizzdb`, `halt`,
  `hash-threshold` (with zero-dependency RFC 1321 MD5 digest verification), `valuesort`,
  `rowsort`, `nosort`, `statement error [substring]`, and official one-value-per-line results,
  covered by unit test `sqllogictest_directives_onlyif_skipif_halt_valuesort_and_hash`.
- **Curated external `.slt` corpora (`crates/rizzdb-query/tests/slt/`):**
  - `05_official_slt_pg_evidence.slt` (Public Domain, SQLite `sqllogictest` PostgreSQL dialect
    `evidence/` & `select1–5` style 3VL, compound predicates, `valuesort`, and `hash-threshold`).
  - `06_datafusion_pg_compat.slt` (Apache-2.0, adapted from Apache DataFusion `pg_compat/` for PG
    null, coercion, `UNION`, and decimal/text typing).
  - `07_duckdb_rigger_regressions.slt` (MIT, adapted from DuckDB `test/issues/rigger/` minimized
    SQLancer logic-bug reproducers, plus `AVG(numeric)` all-NULL group regression).
  - Fast-tier corpus (`sqllogictest_corpus_passes_on_every_storage`) runs across `Reference`,
    `Lsm`, and `Column` storage in ~0.21 s (well under the `< 1 s` CI budget).
- **Diff-tier randomized SLT sweep (`crates/rizzdb-query/tests/diff/slt_corpus.rs`):** runs
  seeded `random/expr`, `random/groupby`, and `random/aggregates` queries across `Reference`,
  `Lsm`, and `Column` storage.
  - **Engine bug caught & fixed:** `slt_random_expr_groupby_aggregates_match_across_all_storages`
    immediately surfaced a real panic (`result column "avg(amt)" has the wrong type: Decimal(38, 16)
    vs Decimal(38, 2)`) when `GROUP BY ... HAVING ...` projected a harmonized `AVG(numeric)`
    column whose actual scale differed from the static plan type (e.g. all-NULL groups). Fixed
    schema type propagation in `crates/rizzdb-query/src/join.rs` (`LogicalPlan::Project` and
    `eval_join_projected`) and `crates/rizzdb-query/src/sql/vec_expr.rs` (`exec_vec_agg`).
- **Tiny TPC-H differential suite (`tests/pg_regress/tpch_tiny.sql`):** added 8-table TPC-H
  analytical subset (`Q1`, `Q3`, `Q5`, `Q6`, `Q10`, `Q12`, `Q14`, `Q19`) against live PostgreSQL
  16 across `row` and `column` layouts (**80 passed, 3 categorized skips, 0 failed**).
- **Repeatable 12-category PCI scorecard & skip-manifest auditor (`scripts/pg_pci_scorecard.py`):**
  - Overall PCI score: **81.5%** across 12 categories (**49** full, **3** partial, **10**
    unsupported / non-goal / planned out of 62 items): C1 `83.3%`, C2 `91.7%`, C3 `70.0%`, C4
    `80.0%`, C5 `85.7%`, C6 `80.0%`, C7 `80.0%`, C8 `80.0%`, C9 `80.0%`, C10 `90.0%`, C11
    `75.0%`, C12 `75.0%`.
  - Audited skip manifest: **32** `tests/pg_regress/*.sql` files + **7** `tests/pg_isolation/*.spec`
    files, **107** structured `@skip[...]` tags (`76` `non-goal:*`, `31` `planned:ISS-XXXX`, 0
    untagged).
  - Synced `docs/postgresql-compatibility.md` and filed prioritized backlog issue `ISS-6bgk`
    (`MS-0023`) for `SERIAL` sequences, `UUID`, `TIMESTAMPTZ`, `COPY TO STDOUT`, and
    `CREATE SCHEMA`.
- **Verification:** `scripts/check-scripts.py` (54 Python files + `PciScorecardTest`),
  `scripts/check-closeout.py --fast` (1,466 / 1,466 passed), `slt_corpus` diff sweep (1 / 1
  passed across 3 storages), live `scripts/verify-pg-compat.py --expect-pg-major 16` (**3,248
  passed, 0 failed** vs. PG 16.16), and `scripts/verify-orm-compat.py --require-all` (**322
  passed, 51 categorized skips, 0 failed**).

