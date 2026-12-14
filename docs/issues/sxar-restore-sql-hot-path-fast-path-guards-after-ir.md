---
id: ISS-sxar
title: "Restore SQL hot-path fast-path guards after IR and coercion consolidation"
status: done
priority: P1
milestone: MS-0029
depends: []
created: 2026-12-14
closed: 2026-12-14
---

# ISS-sxar — Restore SQL hot-path fast-path guards after IR and coercion consolidation

## Goal

Same-host release benchmarking at `MS-0029` closeout against the pre-milestone baseline (`83ca031`) surfaced hot-path per-query overhead introduced during the SQL IR and coercion refactor (`ISS-17np`):

1. `unify_float_branch_exprs` built the scan schema (`build_scan_schema`) unconditionally before checking `select_has_coercion_candidate`, adding ~10–13 µs to every SQL query without `CASE`/`COALESCE`/`GREATEST`/`LEAST` (e.g. `sql_fts_topk_bm25` 0.051 → 0.064 ms, `sql_pk_point` 0.022 → 0.028 ms).
2. `infer_plain_operand_dt` cloned the scan schema and constructed a `ScopeStack` + `TypedExpr` per comparison operand in `expr_has_non_coercible_mixed_cmp`, adding ~94 µs to 50-way `IN` lists (`sql_pk_in_50` 0.235 → 0.329 ms).
3. `rewrite_json_dot_paths` ran catalog lookups and deep-cloned `SelectStmt` whenever a referenced table contained a `JSON` column, even when no qualified column reference or JSON dot-path existed in the query.
4. `exec_select_plain` and streaming execution unconditionally formatted `format!("{physical}")` into `LAST_SQL_PLAN` even outside `execute_sql_query_with_stats`.

Restore zero-allocation fast-path guards across all four sites while preserving canonical `rizzdb-sql` typing (`ADR-0062`) and bring all four benchmark suites (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`) within `<= 10%` of the `83ca031` baseline.

## Outcome

Restored zero-allocation fast-path guards across the SQL frontend and executor:
- Exported `rizzdb_sql::select_has_coercion_candidate` (`crates/rizzdb-sql/src/{coercion.rs,lib.rs}`) and checked it before `build_scan_schema` in `unify_float_branch_exprs` (`crates/rizzdb-query/src/sql/expr_eval/mod.rs`).
- Replaced per-comparison `Vec`/`ScopeStack` allocations in `infer_plain_operand_dt` (`crates/rizzdb-query/src/sql/expr_eval/scan.rs`) with direct column/literal resolution delegating aggregate output types to `rizzdb_sql::agg_output_type`.
- Added read-only qualified-column and JSON-dot pre-checks in `rewrite_json_dot_paths` (`crates/rizzdb-sql/src/describe.rs`) so queries without JSON dot-paths skip catalog lookups and `SelectStmt` AST cloning.
- Guarded `format!("{physical}")` and `LAST_SQL_PLAN` writes in `crates/rizzdb-query/src/sql/mod.rs` with a thread-local `CAPTURE_SQL_PLAN` RAII guard enabled only inside `execute_sql_query_with_stats`.

Verification:
- `scripts/check-closeout.py --pre-push`: 8/8 passed (1564/1564 tests).
- Same-host `--release` benchmarks vs `83ca031` baseline: `sql_pk_point` `0.018–0.021 ms` (vs `0.022 ms`), `sql_pk_in_50` `0.218–0.247 ms` (vs `0.235 ms`, down from `0.329 ms`), `sql_pk_range_100` `0.074–0.087 ms` (vs `0.083 ms`), `sql_fts_topk_bm25` `0.050 ms` (vs `0.051 ms`, down from `0.064 ms`), `eshop-analytics` Q1–Q3 `0.877 / 1.820 / 1.367 ms` (vs `0.946 / 1.794 / 1.349 ms`); all four suites within `<= 10%` of baseline.
- No ADR required (local performance optimization preserving `ADR-0062` semantics).
