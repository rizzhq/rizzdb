---
id: ISS-ck0p
title: "Fix MS-0029 Red-Team audit P0 defects and resource-bound P1s"
status: done
priority: P0
milestone: MS-0029
depends: []
created: 2026-12-14
closed: 2026-12-14
---

# ISS-ck0p — Fix MS-0029 Red-Team audit P0 defects and resource-bound P1s

## Goal

Remediate all 6 confirmed P0 correctness defects and key resource-bound / validation P1 findings
surfaced by the fresh blind 4-domain Red-Team audit round over the refactored `MS-0029`
subsystems:

1. **Domain 1 P0-1 (`crates/rizzdb-txn/src/fts.rs`):** `DecodedFtsCol::Shredded::feed_row` fed
   shredded `text_subcols` before `residual` (and without path-segment sorting), scrambling FTS
   phrase token positions relative to canonical JSON traversal order (`json_for_each_scalar`).
2. **Domain 3 P0-1 (`crates/rizzdb-sql/src/decorrelate.rs`, `crates/rizzdb-query/src/sql/subquery/decorrelate.rs`):**
   `NATURAL JOIN` shadowed right-side columns shifted `SlotId` indices vs. `SELECT *` outer/inner
   scans in `try_exec_decorrelated`, causing silent wrong column reads or OOB errors.
3. **Domain 3 P0-2 (`crates/rizzdb-sql/src/decorrelate.rs`, `crates/rizzdb-query/src/sql/subquery/decorrelate.rs`):**
   `STRING_AGG` / `STRING_AGG_DISTINCT` and `ORDER BY` aggregates were omitted from decorrelation
   aggregate detection, causing silent false negatives on `EXISTS (SELECT STRING_AGG(...))` and
   runtime failures on valid SQL.
4. **Domain 3 P0-3 (`crates/rizzdb-query/src/sql/subquery/correlated.rs`):** `subst_outer_in_select`
   and `select_refs_outer` did not accumulate sibling/enclosing CTE column schemas, allowing outer
   columns to hijack unqualified columns from sibling CTEs and inner derived tables.
5. **Domain 4 P0-1 (`crates/rizzdb-query/src/sql/expr_eval/agg.rs`):** `qualify_group_by_for_join`
   iterated raw `&def.columns` instead of `def.live_columns()`, letting dropped columns collide
   with live join columns and resolve dropped columns to the wrong table.
6. **Domain 4 P0-2 (`crates/rizzdb-query/src/sql/json_pushdown.rs`):** `try_extract_filter` pushed
   non-orderable `Json` range comparisons (`meta > $1`) into `range_filters` instead of leaving
   them for rejection.
7. **Key Resource-Bound & Correctness P1s:**
   - `BudgetGuard` / `Meter::charge` (`crates/rizzdb-query/src/budget.rs`): track pool-charged
     bytes separately so `FREE_BYTES`-backed guards never refund live `pool.used`.
   - `JsonShredded` (`crates/rizzdb-lsm/src/encoding/mod.rs`): enforce a shared
     `BoundedDecodeSink` across all shredded subcolumns in `check_all` and `reconstruct_shredded_at`.
   - `fts_exec_snapshot` (`crates/rizzdb-txn/src/fts.rs`): bound overlay memory against
     `max_build_bytes` (falling back to `fts_scan_fallback`) and poll `check_query_cancel()`.
   - `VirtualReader::prune_since` (`crates/rizzdb-query/src/sql/subquery/`): reclaim scoped `by_id`
     entries across correlated iterations; meter decorrelated hash tables via `value_bytes`.
   - `sanity_checker::verify_plan` wired into `plan_bound` and `fast_pk_point` in debug builds;
     native 64-bit `Candidates::and_not` in `facets/bitmap_exec.rs`; `check_cancel()` in
     `facets/sort_rows.rs`; `charge_batch` + `validate_distinct_order_by` in `fts_pushdown.rs`;
     `MIN`/`MAX` on `Json` rejected; `ABS(i64::MIN)` returns `NumericOverflow`; `ORDER BY Json`
     rejected in decorrelated path.
   - Transactional `Statement::Truncate` routed to O(1) `Txn::truncate_table`; `COPY FROM STDIN`
     checks `txn.writable()` before `CopyInResponse` and holds one `StatementClockGuard` across
     the entire `COPY` statement.

## Behavior

- Every P0 reproducer above produces exact PostgreSQL-compatible results/errors across live,
  reopened, column-primary, and row-primary engines.
- All resource-bound and cancellation P1s are enforced by construction with zero leaks or refund
  corruption.

## Tests

- `rizzdb-query::budget::tests::budget_guard_from_free_allowance_never_refunds_pool_used`
- `rizzdb-query::fast::sql::fts::shredded_json_fts_phrase_preserves_canonical_key_order`
- `rizzdb-query::fast::sql::fts::ms0029_red_team_p0_and_p1_regressions`
- Full `scripts/check-closeout.py --pre-push`.

## Outcome

- Fixed all 6 confirmed P0 defects from the fresh blind 4-domain Red-Team audit round:
  1. Shredded JSON FTS bulk builds (`crates/rizzdb-txn/src/fts.rs`): sorted shredded text
     subcolumns by canonical path-segment order (`path.split('.')`) and fell back to reconstructed
     JSON rows when both text subcolumns and residual exist.
  2. Decorrelation `NATURAL JOIN` `SlotId` shift (`crates/rizzdb-sql/src/decorrelate.rs`,
     `crates/rizzdb-query/src/sql/subquery/decorrelate.rs`): excluded `NATURAL JOIN` (outer and
     inner) from `SELECT *`-backed decorrelation.
  3. Decorrelation aggregate detection (`crates/rizzdb-sql/src/decorrelate.rs`,
     `crates/rizzdb-query/src/sql/subquery/decorrelate.rs`): recognized `STRING_AGG` /
     `STRING_AGG_DISTINCT` and `ORDER BY` aggregates.
  4. Correlated sibling CTE / derived-table scope shadowing (`crates/rizzdb-query/src/sql/subquery/correlated.rs`):
     accumulated enclosing and prior sibling CTE output column names across `select_refs_outer`
     and `subst_outer_in_select`.
  5. Dropped-column `GROUP BY` join resolution (`crates/rizzdb-query/src/sql/expr_eval/agg.rs`):
     iterated `def.live_columns()` and normalized schema-qualified table names in
     `qualify_group_by_for_join`.
  6. Non-orderable `Json` range pushdown (`crates/rizzdb-query/src/sql/json_pushdown.rs`):
     guarded plain range extraction with `op == CmpOp::Eq || data_type.is_orderable()`.
- Fixed resource-bound and validation P1 findings across all 4 domains (`BudgetGuard` pool-charged
  tracking, `JsonShredded` aggregate `BoundedDecodeSink`, `fts_exec_snapshot` overlay bound +
  cancellation, `VirtualReader::prune_since`, `value_bytes` metering in decorrelated hash tables,
  `sanity_checker::verify_plan` wired into `plan_bound` and `fast_pk_point`, native 64-bit
  `Candidates::and_not` in `facets/bitmap_exec.rs`, `facets/sort_rows.rs` cancel polling,
  `fts_pushdown` batch metering + `validate_distinct_order_by`, `MIN`/`MAX` on `Json` rejection,
  `ABS(i64::MIN)` `NumericOverflow`, `ORDER BY Json` rejection in decorrelated path, transactional
  `Statement::Truncate` routed to `Txn::truncate_table`, and `COPY FROM STDIN` `READ ONLY` check +
  single `StatementClockGuard`).
- Verified via `scripts/check-closeout.py --pre-push` (8/8 steps passed, 1564/1564 tests).


