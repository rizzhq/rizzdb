---
id: ISS-a1d5
title: "Randomized SQL differential oracle against SQLite with ALTER TABLE, JSON, FTS, and never-panics invariant"
status: planned
priority: P1
milestone: MS-0009
depends: [ISS-5we3]
created: 2026-12-09
---

# ISS-a1d5 — Randomized SQL differential oracle against SQLite with ALTER TABLE, JSON, FTS, and never-panics invariant

## Goal

Close the SQL verification blind spot identified by all three 2026-12-09 reviews
([Fable](../reviews/2026-12-09-fable.md), [Carbon](../reviews/2026-12-09-carbon.md)):

- Today `tests/model` generates only single-table `BoundQuery` predicates over scalar columns, and
  the SQLite differential consists of 55 hand-written queries over static schemas. Every SQL P0
  defect (`DROP COLUMN` + `JOIN`, mixed-scale `Decimal` in `CASE`, `IN (SELECT ...)`, `NULLIF`
  type-mismatch panics, CTE inlining, JSON/FTS pushdown divergence) escaped CI because no
  randomized harness exercises SQL strings end to end.
- Build a deterministic, seed-driven (`rizzdb_seed`) grammar-based SQL generator and differential
  oracle in `tests/diff/`:
  - Generates schemas and histories including `ALTER TABLE ADD/DROP COLUMN`, `JOIN` (inner/left/
    cross), CTEs, subqueries (`IN`, `EXISTS`, scalar), `CASE`/`COALESCE`/`NULLIF`, `Decimal`
    mixed scales, `JSON` (including floats, `-0.0`, `u64 > i64::MAX`, nested objects, arrays)
    across memtable, flush, and compaction, and `FTS` / `bm25()`.
  - Compares RizzDB (row and column storage, indexed and unindexed) against SQLite (and against an
    unoptimized scan oracle for RizzDB-specific features like FTS/JSON facets), checking both
    **all output columns** and **wire/column types** (including empty results and `LIMIT 0`).
  - Generates intentionally ill-typed, deeply nested, and malformed SQL statements asserting a
    strict **"never panics, never exceeds memory/time budget"** invariant (errors must be clean
    `Err(...)`).
  - Keeps a compact deterministic smoke case in `tests/fast` (`< 1 s`) and runs deep randomized
    sweeps in `tests/diff` (`nightly.yml` + release differentials).

When this closes: the randomized SQL differential and never-panics suite runs in both fast smoke
mode and deep `tests/diff` / release-differential mode, reproduces deterministically via
`RIZZDB_SEED`, and covers `ALTER TABLE`, `JOIN`, `Decimal`, `JSON`, and `FTS`.
