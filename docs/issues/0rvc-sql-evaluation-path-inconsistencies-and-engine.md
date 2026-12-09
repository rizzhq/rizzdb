---
id: ISS-0rvc
title: "Unify SQL evaluation onto LogicalPlan, resolve SQL path inconsistencies, and extract rizzdb-sql crate"
status: planned
priority: P1
milestone: MS-0019
depends: [ISS-fee0, ISS-ky3t, ISS-6gqb]
split-from: ISS-w2e6
created: 2026-12-09
---

# ISS-0rvc — Unify SQL evaluation onto LogicalPlan, resolve SQL path inconsistencies, and extract rizzdb-sql crate

## Goal

Retire the fragmented 5-path SQL execution layer (`SelectFastPath`, `fts_pushdown`,
`json_pushdown`, `vec_expr`, `expr_eval`) in `crates/rizzdb-query/src/sql/` by lowering scalar,
JSON, and FTS expressions onto one typed `LogicalPlan` + vectorized batch executor, fixing every
SQL evaluation-path discrepancy from Fable ([finding D3](../reviews/2026-12-09-fable.md)) and
Carbon ([finding D10, P1 #3](../reviews/2026-12-09-carbon.md)), and locking the boundary in a
dedicated `rizzdb-sql` crate (the non-SQL items originally bundled in `ISS-0rvc` were split into
`ISS-8hv1`, `ISS-0cx5`, `ISS-6gqb`, and `ISS-mgeg`):

- **Single evaluation & binding semantics:**
  - Unify identifier case folding across binder and expression evaluation.
  - Eliminate vectorized-vs-row divergence (`SUM(Decimal)` with scalar `WHERE` functions,
    `ORDER BY` non-projected columns, `SUBSTR(s, 0, n)` PostgreSQL/SQLite parity, `NATURAL JOIN`
    no longer parsed as alias + cross join).
  - Fix spurious `division by zero` from CTE/derived-table `AND` flattening (safe filter ordering /
    short-circuit evaluation) and single-ref vs. multi-ref FTS CTE inlining inconsistency.
  - Apply `TableDef` column defaults on omitted columns in `INSERT` and coerce numeric literals
    for `Decimal` columns; validate ungrouped columns even when `HAVING` yields 0 groups.
  - Fix `i64::MIN` (`-9223372036854775808`) lexing, standard SQL `/* ... */` block comments, and
    `CHAR_LENGTH` runtime support (already advertised in `describe.rs`).
- **Architectural boundary (`rizzdb-sql` crate, `ADR-0041` amendment):**
  - Extract the SQL frontend (`lexer`, `parser`, `binder`, `describe`, `LogicalPlan` lowering) into
    `crates/rizzdb-sql` depending only on `rizzdb-core` (and plan IR) — never directly on
    `TableReader` or sidecar index stores — so future SQL features cannot grow shadow evaluators.

When this closes: all SQL statements lower through the unified `LogicalPlan` pipeline with zero
vectorized-vs-row behavioral drift, `rizzdb-sql` is enforced in the `xtask` workspace DAG, and
every SQL discrepancy above has a fast-tier regression test.
