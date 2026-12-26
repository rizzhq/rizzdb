---
id: IS-2rwv
title: "Fix SQL binder type/param/CTE gaps and exec-subq correlated-filter, guard-pull, Apply ordering, and spilled-window bounds"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-2rwv — Fix SQL binder type/param/CTE gaps and exec-subq correlated-filter, guard-pull, Apply ordering, and spilled-window bounds

## Goal

Close all Round 6 blind BARS findings across `sql` (4 P1, 2 P2) and `exec-subq` (2 P0, 3 P1, 1 P2) systemically:

1. **`sql` binder & `describe` invariants:**
   - Infer `Bool` on bare `$n` in `bind_condition` (`WHERE`/`HAVING`/`JOIN ON`) and `ON CONFLICT DO UPDATE ... WHERE`, and reject non-boolean operands in `AND`/`OR`/`NOT` and `ON CONFLICT WHERE` at bind time.
   - Enforce `check_comparable_pair` on simple `CASE operand WHEN w` (including typed `NULL::int` vs `'abc'::text`).
   - Propagate target column types into bare `$n` projections of `INSERT ... SELECT` (in both `bound.rs` and `describe.rs`) and coerce untyped `NULL` / string literals across `UNION` branches as well as single `SELECT`.
   - Compute merged `DataType::common_type` for `NATURAL FULL JOIN` `COALESCE` in `ScopeEntry::to_expr`.
   - Reject duplicate CTE names within the same `WITH` clause (case-insensitive) and fix `describe.rs` `EXCLUDED` scope to use `push_join(..., true)`.
2. **`exec-subq` correctness & spilled window coverage:**
   - **P0 #1:** Generalize `\0wfilt` two-stage isolation in `split_correlated` whenever correlated `WHERE` / `INNER JOIN ON` coexists with any post-filter subquery in `SELECT`/`HAVING`/`ORDER BY`.
   - **P0 #2:** Pull guard-position uncorrelated subqueries in `CASE`/`AND`/`OR`/`COALESCE` via `PullMode::with_pull_all`, accept pulled guard subqueries in `apply_shaped`/`apply_of`, and never fall through from failed `split_correlated` to eager `WithSubqueries` when `has_lazy_uncorrelated` is true.
   - **P1 #3:** Evaluate `Apply::run` multi-step batches row-major so volatile steps advance row-by-row left-to-right.
   - **P1 #4:** Split `EmptySkip` into `OnEmptyFrom` vs `OnEmptyFiltered` so pure `WHERE` conjuncts (`WHERE false`, `WHERE id = -999`) suppress eager `SELECT`-list scalar subquery evaluation on 0 surviving rows.
   - **P1 #5 & P2 #6:** Add a unified two-cursor `SpillFile` frame-bounds stream (`window/spilled_frames.rs`) supporting general constant-offset `ROWS`, `GROUPS`, and `RANGE` frames for `FIRST_VALUE`/`LAST_VALUE`/`NTH_VALUE` and windowed aggregates in bounded memory, and validate temporal-vs-interval `RANGE` offset compatibility in `eval_spilled_last_value_current`.

## References

- `refs/postgres/src/backend/parser/parse_expr.c` (boolean operator/clause checks and simple `CASE` comparability)
- `refs/postgres/src/backend/parser/parse_cte.c` (duplicate CTE name rejection within one `WITH`)
- `refs/postgres/src/backend/executor/nodeWindowAgg.c` (two-cursor tuplestore frame streaming for `ROWS`/`GROUPS`/`RANGE`)

## Outcome

- Hardened `crates/rizzdb-sql/src/ir/{bind_expr.rs,helpers.rs,scope.rs,bind_query.rs}`, `crates/rizzdb-sql/src/bound.rs`, and `crates/rizzdb-sql/src/describe.rs` for boolean clauses/operators, simple `CASE` comparability, `INSERT ... SELECT` `$n` hints and `UNION` literal coercion, `NATURAL FULL JOIN` common-type `COALESCE`, duplicate `WITH` CTE rejection, and `EXCLUDED` scope parity.
- Fixed `crates/rizzdb-exec/src/subquery/{split.rs,apply.rs,mod.rs}` for generalized `\0wfilt` isolation, guard-position uncorrelated subquery pulling, no-eager-fallback invariant, row-major `Apply::run`, and `EmptySkip::OnEmptyFiltered` probing.
- Added `crates/rizzdb-exec/src/window/spilled_frames.rs` and wired it into `window/{spilled.rs,frame.rs,sliding.rs}` alongside temporal-vs-interval `RANGE` offset validation.
- Added permanent regression tests in `crates/rizzdb-query/tests/fast/sql/{subquery_and_setop_oracle.rs,type_integrity_and_planner_oracle.rs}` covering every defect class.
