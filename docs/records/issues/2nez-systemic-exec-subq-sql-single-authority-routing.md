---
id: IS-2nez
title: "Systemic exec-subq/sql single-authority routing, short-circuit DML, UNION scope, and perturbation oracle"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-2nez — Systemic exec-subq/sql single-authority routing, short-circuit DML, UNION scope, and perturbation oracle

## Goal

Eliminate Round 5 blind BARS findings in `exec-subq` (2 P0, 1 P1) and `sql` (1 P1) systemically rather than via isolated patches, record the "Fix the class, not the line" engineering guardrail in `AGENTS.md` and `docs/project/development-process.md`, and add an automated SQL/subquery/tight-pool perturbation oracle in CI:

1. **`exec-subq` P0 #1 (eliminate `unreachable!` in `soft_in`):** Carry the actual `Option<Error>` (`MemoryBudgetExceeded`) from `Sub::value_inner` in `SubEval::SpillIn` instead of re-calling `held.grow(needed)?` after the subquery iterator's reservation drops.
2. **`exec-subq` P0 #2 (single-authority `split.rs`/`apply.rs` routing):** Replace divergent `has_any` vs `has_correlated` checks between `split_correlated`, `left_join_apply_shaped`, and `left_join_apply_of` with one shared single-authority `needs_apply_eval` classifier and short-circuit-preserving `plain_on` splitting in `CorrelatedLeftJoin`.
3. **`exec-subq` P1 (single-authority short-circuit guards in DML `RowExprPlan`):** Replace unguarded `extract_row_subs` in `row_subs.rs` with the shared `split.rs` guarded-extraction engine (`ApplyStep` + short-circuit guards for `CASE`/`AND`/`OR`/`COALESCE`) so untaken DML branches never evaluate subqueries or volatile side effects.
4. **`sql` P1 (PostgreSQL-exact `UNION`/`INTERSECT`/`EXCEPT` `ORDER BY` scoping):** Bind trailing set-operation `ORDER BY` after `select.unions` strictly against the unified set-operation output schema (unqualified output aliases or ordinals only; reject input-scope columns, qualified columns, and expressions in `Strict` mode matching PostgreSQL `transformSetOperationStmt`).
5. **Systemic CI oracle:** Add a SQL subquery/set-op/tight-pool perturbation oracle covering unrewritable `IN (SELECT ...)` under tight `QueryMemoryPool`, `LEFT JOIN ON` guarded/volatile subqueries, short-circuit DML subqueries (`UPDATE`/`INSERT`/`RETURNING`), and `UNION`/`INTERSECT`/`EXCEPT` `ORDER BY` scoping.

## References

- `refs/postgres/src/backend/parser/analyze.c` (`transformSetOperationStmt`, lines 1910–2015): set-operation `ORDER BY` namespace isolation and output-column-only rule.
- `refs/duckdb/src/planner/binder/query_node/bind_setop_node.cpp`: set-operation output-schema binding and modifier resolution.

## Outcome

Systemically closed all Round 5 blind BARS findings in `exec-subq` (2 P0, 1 P1) and `sql` (1 P1), recorded the "Fix the class, not the line" guardrail in `AGENTS.md` and `docs/project/development-process.md`, and added a permanent SQL subquery/set-op/tight-pool perturbation oracle:

- **`exec-subq` P0 #1 (eliminate `unreachable!` in `soft_in`):** Changed `SubEval::SpillIn` in `crates/rizzdb-exec/src/subquery/mod.rs` to carry `oom: Option<Error>` captured directly from `held.grow(delta)` in `Sub::eval_in_set`, removing the panic on unrewritable `IN (SELECT ...)` when the subquery iterator's reservation drops before fallback.
- **`exec-subq` P0 #2 (single-authority routing):** Extracted `needs_apply_eval` and `PullMode` (`pull_correlated_guarded`, `pull_all_guarded`) in `crates/rizzdb-exec/src/subquery/split.rs` and shared them across `split_correlated`, `apply_shaped`, `apply_of`, `left_join_apply_shaped`, and `left_join_apply_of` (`crates/rizzdb-exec/src/subquery/apply.rs`) with short-circuit-preserving `plain_on` splitting, eliminating the `LEFT JOIN ON` planner recursion crash.
- **`exec-subq` P1 (short-circuit DML `RowExprPlan`):** Rewrote `crates/rizzdb-exec/src/subquery/row_subs.rs` to use the shared `pull_all_guarded` + `pulled_to_steps` + `ApplyStep` engine so untaken `CASE`/`AND`/`OR`/`COALESCE` branches in `UPDATE`/`INSERT`/`ON CONFLICT`/`RETURNING` never evaluate erroring or volatile subqueries.
- **`sql` P1 (PostgreSQL-exact set-op `ORDER BY` scoping):** Deferred trailing `UNION`/`INTERSECT`/`EXCEPT` `ORDER BY` binding in `crates/rizzdb-sql/src/ir.rs` until after `unions` and unified `output_schema` resolution, binding strictly against unqualified output column names or ordinals and restoring `saved_windows` on every error path.
- **Verification & oracle:** Added `crates/rizzdb-query/tests/fast/sql/subquery_and_setop_oracle.rs` (4 tests covering tight-pool sweeps 4 KiB–2 MiB on unrewritable `IN`, guarded/volatile `LEFT JOIN ON` matrices, DML short-circuit `CASE`/`COALESCE`/`AND`/`OR`/`ON CONFLICT`/`RETURNING`, and set-op `ORDER BY` bind/describe/execute checks). Full `scripts/check-closeout.py --pre-push` passed **21/21** (`xtask check-disallowed`, `xtask health --check`, clippy, nextest, `bench-smoke`, `pg-regress` 3,862/0, `pgwire` 35/0, SQLAlchemy/psycopg 433/0).

