---
id: ISS-pajv
title: "Integrate official sqllogictest (PostgreSQL dialect), DataFusion pg_compat, DuckDB Rigger corpus, and PCI compatibility scorecard"
status: planned
priority: P2
milestone: MS-0027
depends: [ISS-2e9h]
created: 2026-12-12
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
