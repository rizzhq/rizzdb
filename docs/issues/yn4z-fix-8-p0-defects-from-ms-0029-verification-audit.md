---
id: ISS-yn4z
title: "Fix 8 P0 defects from MS-0029 verification audit"
status: done
priority: P0
milestone: MS-0029
depends: []
created: 2026-12-14
closed: 2026-12-14
---

# ISS-yn4z — Fix 8 P0 defects from MS-0029 verification audit

## Goal

Remediate the 8 confirmed P0 defects (plus 1 adjacent P1) identified across the 4-domain blind
verification audit on `88c52dd` (Domain 4: 0 P0s; Domain 2: 1 P0; Domain 1: 3 P0s in query
facets; Domain 3: 4 P0s):

- **Domain 1 (Query Facets — 3 P0s):**
  - Require `col_type.admits(v)` in `facets::plan::take_range` so cross-precision `Decimal`
    bounds remain in residual rather than failing `KeyRange::index` with `TypeMismatch`.
  - Stream the `bitmap_json_counts` uncommitted-write fallback via `facet_candidate_ids` in
    bounded 4,096-row chunks with `BudgetGuard` (`facets/bitmap_exec.rs`).
  - Chunk final page hydration by 4,096 rows with per-chunk `BudgetGuard`, cancellation checks,
    and incremental output metering in `facet_rows_inner` (`facets/sort_rows.rs`).
- **Domain 2 (Staged DDL Bounds & Bulk-Load Publish — 1 P0 + 1 P1):**
  - Enforce `MAX_STAGED_DDL_OPS` (256 ops/txn) across all transactional DDL entry points, track
    cumulative `staged_unique_bytes` across `create_index_def` calls (rewound on rollback), and
    cap `DEFAULT`/`CHECK` expression lengths (`16 KiB` per expression, `64 KiB` per table) in
    `TableDef::validate`.
  - Pass `images` matching `mutations.len()` in `CommitFence::publish_bulk_load`.
- **Domain 3 (SQL Parser, UNION & Correlated Subqueries — 4 P0s):**
  - Extend `j.on` scope with the right-hand table for `JoinKind::Semi | JoinKind::Anti` across
    all 4 walkers in `correlated.rs` (`join_on_scope_with_ctes`).
  - Match runtime derived/CTE output column names (`expr_{i}` and `AggFunc::output_name`) and
    skip `Semi`/`Anti` right tables in `select_output_column_names` (`correlated.rs`).
  - Recursively count nested `PG_ARRAY` leaves (`count_array_cast_leaves`) when charging
    `MAX_AST_NODES` for multi-dimensional array casts in `parser.rs`.
  - Compute exact wildcard-expanded literal-`NULL` masks against `vreader` in
    `exec_union_in_virtual` (`subquery/mod.rs`) so unresolved `Unknown` expressions (e.g.,
    scalar subqueries) are never misclassified as untyped `NULL`.

## Outcome

Fixed all 8 P0 defects and 1 P1 publish-contract mismatch across `rizzdb-core`, `rizzdb-sql`,
`rizzdb-txn`, and `rizzdb-query`, and added `verification_round2_p0_regressions` in
`crates/rizzdb-query/tests/fast/sql/fts.rs`. All pre-push closeout checks passed.

