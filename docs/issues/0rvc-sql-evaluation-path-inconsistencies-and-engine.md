---
id: ISS-0rvc
title: "Unify SQL evaluation onto LogicalPlan, resolve SQL path inconsistencies, and extract rizzdb-sql crate"
status: done
priority: P1
milestone: MS-0019
depends: [ISS-fee0, ISS-ky3t, ISS-6gqb]
split-from: ISS-w2e6
created: 2026-12-09
adrs: [ADR-0041]
closed: 2026-12-10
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

## Outcome

- Extracted the pure zero-dependency SQL frontend (`lexer`, `parser`, `describe`, `binder`,
  `LogicalPlan` IR, `rewrite_json_dot_paths`) into `crates/rizzdb-sql` depending solely on
  `rizzdb-core` via the narrow `CatalogLookup` seam, enforced in `tools/xtask/src/lint.rs`
  (`WORKSPACE_DAG` + `std_locks`), `tests/fixtures/deps/edges.txt`, `ADR-0041` amendment, and
  `README.md`.
- Unified SQL binding & evaluation semantics across `rizzdb-sql`, `rizzdb-query`, and
  `rizzdb-server`:
  - Case-insensitive identifier matching across binder, `ORDER BY`, `INSERT`, `UPDATE`, `ALTER
    TABLE`, `CREATE INDEX`, and PK fast paths.
  - `Decimal` support in `ExprAggState::Sum` / `Avg`, unary `-`, and `ABS` via `ADR-0026` helpers
    in `rizzdb-core/src/types.rs` (`Value::sum_accum`, `as_numeric_f64`, `try_neg_decimal`,
    `try_abs_decimal`, `coerce_numeric_literal`).
  - `ORDER BY` non-projected columns in the non-aggregate `LogicalPlan` binder (with post-sort
    `Project` routed through `execute_logical`).
  - `NATURAL [INNER | LEFT [OUTER]] JOIN` parsing, binding, and `SELECT *` column deduplication
    (rejecting `NATURAL CROSS JOIN` and `NATURAL JOIN ... ON`).
  - Short-circuit `AND`/`OR` evaluation in both `expr_eval` and vectorized `vec_expr` (using
    `gather_batch` on active rows), eliminating spurious division-by-zero from CTE/derived-table
    flattening; disabled `pass_through` / `flatten_derived_select` for FTS CTEs so single-ref and
    multi-ref FTS CTEs behave identically.
  - `TableDef::default_of` application on omitted `INSERT` columns, numeric literal coercion for
    `Decimal` columns in `INSERT`/`UPDATE`/`ALTER TABLE ADD COLUMN`, and upfront ungrouped-column
    validation in `finish_agg_rows` even when `HAVING` yields 0 groups or the table is empty.
  - `i64::MIN` (`-9223372036854775808`) lexing/folding, nested `/* ... */` SQL block comments
    across `rizzdb-sql` and `rizzdb-server::split_statements`, `CHAR_LENGTH` runtime support, and
    PostgreSQL/SQLite 1-based `SUBSTR(s, 0, n)` parity.
- Added fast-tier regression suite `sql_semantics_unification_and_edge_cases` in
  `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs` (0.033s). Verified with full workspace
  `check-closeout.py --changed` (1,512/1,512 CI tests, `fmt`, `clippy`, `xtask`, `records check`),
  `scripts/check-scripts.py`, and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
