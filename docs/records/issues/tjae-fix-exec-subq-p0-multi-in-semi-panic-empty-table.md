---
id: IS-tjae
title: "Fix exec-subq P0 multi-IN Semi panic, empty-table agg CardinalityViolation, window spill latch, decorrelate/split, and sql coercion/DML P1s"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-tjae — Fix exec-subq P0 multi-IN Semi panic, empty-table agg CardinalityViolation, window spill latch, decorrelate/split, and sql coercion/DML P1s

## Goal

Fix all Round 4 independent blind BARS P0 and P1 findings in `exec-subq` (2 P0, 4 P1) and `sql` (4 P1):

- **`exec-subq` P0 #1:** Remove bogus `next_slot += 1` in `try_rewrite_uncorrelated_in_to_semi` (`JoinKind::Semi` adds zero output slots, so 2+ spilled uncorrelated `IN (SELECT ...)` conjuncts previously panicked out-of-bounds in `join.rs`).
- **`exec-subq` P0 #2:** Track `skip_on_empty_from` per `Sub` in `eval_with_subqueries` so ungrouped aggregates over empty tables (`SELECT count(*), (SELECT id FROM two_rows) FROM empty_t`) propagate `CardinalityViolation` instead of returning `(0, NULL)`.
- **`exec-subq` P1 #1:** Switch `eval_partition_in_mem` and `MonotonicDeque` (in-memory mode) to non-latching soft `try_grow` reservations so `WindowSpecStream` cleanly spills to `eval_partition_spilled` under `Statement`.
- **`exec-subq` P1 #2:** Reject volatile, subquery-bearing, or escaping LHS expressions in `decorrelate::semi_join` and `try_rewrite_uncorrelated_in_to_semi`, coerce synthesized `CmpOp::Eq`, and recurse into `InSubquery.expr` in `pull_guarded`.
- **`exec-subq` P1 #3:** Detect lazy uncorrelated subqueries outside aggregates in `outside_aggregates`, `split_aggregate`, and `rebind_group_expr`.
- **`exec-subq` P1 #4:** Pull volatile short-circuit conditions (`AND`/`OR`/`CASE`/`COALESCE`) once into `ApplyStep::Expr` so `Apply` guards and outer expressions share a single evaluation, and check `Correlated::{lhs, guard}` in `ApplyStep::calls`.
- **`sql` P1 #1:** Coerce derived tables, CTEs, and expression subqueries immediately on bind and sync `BoundFrom::Subquery.columns` in `TypeCoercer::coerce_from` so outer bindings see post-coercion types.
- **`sql` P1 #2:** Validate and coerce `DecimalLiteral` assignments against target column types in `UPDATE SET`, `INSERT VALUES`, and `ON CONFLICT DO UPDATE SET`.
- **`sql` P1 #3:** Check LHS/RHS comparability in `bind_in_subquery_expr` while propagating LHS type into untyped `NULL` subqueries (`1 IN (SELECT NULL)`).
- **`sql` P1 #4:** Evaluate `RETURNING` subqueries against the pre-statement snapshot before mutating rows in `DELETE`, `UPDATE`, and `INSERT` (including `ON CONFLICT`).

## References

- `refs/postgres/src/backend/executor/nodeWindowAgg.c`: window partition spilling without latching statement-level failures.
- `refs/postgres/src/backend/parser/parse_expr.c` (`transformSubLink`): `IN (SELECT ...)` comparability checks and untyped `NULL` typing.
- `refs/postgres/src/backend/executor/nodeModifyTable.c`: pre-statement snapshot visibility for DML `RETURNING` subqueries.

## Outcome

Resolved all 10 Round 4 blind BARS P0/P1 findings across `exec-subq` and `sql`:

- **`exec-subq` (`crates/rizzdb-exec/src/{subquery/, window/, decorrelate.rs}`):**
  - Fixed P0 OOB panic on 2+ spilled uncorrelated `IN (SELECT ...)` conjuncts by keeping `rhs_slot` constant in `try_rewrite_uncorrelated_in_to_semi` (`JoinKind::Semi` adds zero output slots), coerced synthesized `CmpOp::Eq`, and guarded against volatile/subquery/escaping LHS expressions in both `decorrelate::semi_join` and `try_rewrite_uncorrelated_in_to_semi`.
  - Fixed P0 empty-table ungrouped aggregate `CardinalityViolation` suppression by tracking per-`Sub` `skip_on_empty_from` (false for post-aggregate projections/HAVING/ORDER BY on ungrouped aggregates, and false for `LIMIT`/`OFFSET`/table-func args).
  - Switched `eval_partition_in_mem` and in-memory `MonotonicDeque` to non-latching soft `try_grow` reservations (`SoftCharge` / `MonotonicDeque::new_soft`) so `WindowSpecStream` cleanly spills to `eval_partition_spilled` under `Statement`.
  - Extended `outside_aggregates`, `split_aggregate`, and `rebind_group_expr` to handle lazy uncorrelated subqueries outside aggregates using shared short-circuit child walkers; recursed into `InSubquery.expr` in `pull_guarded`.
  - Added `ApplyStep::Expr` to `Apply` and `CorrelatedLeftJoin` so volatile short-circuit conditions (`AND`/`OR`/`CASE`/`COALESCE`) are pulled and evaluated once per row, and checked `Correlated::{lhs, guard}` in `ApplyStep::calls`.
- **`sql` (`crates/rizzdb-sql/src/{ir.rs, coercion.rs, bound.rs}`, `crates/rizzdb-exec/src/dml/{mod.rs, insert.rs}`):**
  - Coerced derived tables, CTEs, and expression subqueries immediately on bind and synced `BoundFrom::Subquery.columns` in `TypeCoercer::coerce_from`.
  - Enforced `coerce_numeric_literal` + `check_assign_literal` on `DecimalLiteral` in `UPDATE SET`, `INSERT VALUES`, and `ON CONFLICT DO UPDATE SET`.
  - Enforced LHS/RHS comparability in `bind_in_subquery_expr` while propagating LHS type into untyped `NULL` subqueries.
  - Evaluated `RETURNING` subqueries against the pre-statement snapshot before writing in `DELETE`, `UPDATE`, and `INSERT` (including `ON CONFLICT`), and split `dml.rs` into `dml/{mod.rs, insert.rs}` to stay under the 1,500 LOC file limit.
- **Verification:** Added permanent regression test `exec_subq_and_sql_r4_fixes` (`crates/rizzdb-query/tests/fast/sql/spill.rs`); full `scripts/check-closeout.py --pre-push` passed 21/21 (`1,875/1,875` nextest, `pg-regress` 3,862/0, `pgwire` 35/0, SQLAlchemy/psycopg 433/0, `xtask health --check` & `check-disallowed` green).
- **Friction / suggestions:** none.
