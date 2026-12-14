---
id: ISS-hcbe
title: "Fix 11 P0 defects from MS-0029 final blind Red-Team audit"
status: done
priority: P0
milestone: MS-0029
depends: []
created: 2026-12-14
closed: 2026-12-14
---

# ISS-hcbe — Fix 11 P0 defects from MS-0029 final blind Red-Team audit

## Goal

Remediate all 11 confirmed P0 defects (plus 1 adjacent P1) identified by the final blind
4-domain Red-Team audit on `c5f8f5b` (`MS-0029` exit criterion 4; Domain 2 reported 0 P0s):

- **Domain 1 (Storage Decode Bounds, FTS & Facets — 4 P0s):**
  - Bound and memoize extracted/coerced values in `decode_json_subcolumn` and
    `gather_json_subcolumn` (`json_shred.rs`) with `BoundedDecodeSink` so `DictText`/`DictFsst`
    extraction cannot amplify heap memory past `MAX_DECOMPRESSED_BYTES`.
  - Count only valid (non-null) fixed-width subcolumn slots in `ValueChunk::check_all`
    (`encoding/mod.rs`) when `JsonShredded` has `residual: Some(_)`, matching `decode_range`.
  - Deduplicate and cap FTS query free tokens/phrases in `parse_query` (`fts/tokenize.rs`) and
    propagate `check_query_cancel()` through `collect_btree_typo_terms`, `resolve_prefix_postings`,
    `collect_typo_matches` (ASCII disk path), `resolve_query_tokens*`, `doc_matches_phrase`, and
    `intersect_*`.
  - Add `Txn::facet_candidate_ids` / `Reader::facet_candidate_ids` and stream `FacetPath::Fetch`
    (`bitmap_exec.rs`) and `candidate_batches` (`sort_rows.rs`) in bounded 4,096-row chunks with
    `BudgetGuard`, plus bound `banded_ranges` and `ordered_ranges` (`facets/plan.rs`).
- **Domain 3 (SQL IR, UNION & Correlated Subqueries — 5 P0s):**
  - Truncate right-hand scope columns after binding `ON` for `JoinKind::Semi | JoinKind::Anti` in
    `SqlBinder::bind_select` (`ir.rs`) and `describe_select_opt` (`describe.rs`).
  - Remove duplicate `sub.ctes` accumulation in `inner_scope_tables_with_ctes` (`correlated.rs`)
    so later CTEs cannot retroactively shadow tables inside earlier CTEs.
  - Recursively unify nested `UNION`/`VALUES` column types via `bound_select_col_type` (`ir.rs`)
    and `apply_union_target_types` (`coercion.rs`).
  - Compute expanded per-column untyped-`NULL` masks via `describe_select_untyped_nulls` in
    `exec_union_in_virtual` (`subquery/mod.rs`) instead of indexing unexpanded `stmt.items`.
  - Preserve right-hand `NATURAL JOIN` columns with a `natural_shadow` mask in
    `collect_scope_schema` and project explicit columns in `base_select` (`correlated.rs`).
- **Domain 4 (PK-Lookup Join Bounds & Atomic Fallback — 2 P0s + 1 P1):**
  - Chunk `get_many_by_pk_projected` (256 keys/chunk) with `BudgetGuard` and `check_cancel()` in
    `try_eval_limit_pk_lookup_join` (`join/lookup.rs`) and `lookup_by_keys` (`join.rs`).
  - Add non-latching `Meter::try_charge` / `BudgetGuard::try_reserve` (`budget.rs`) for
    `JsonBitmapScan` over-budget fallback (`json_pushdown.rs`).

## Outcome

Fixed all 11 P0 defects and 1 P1 TOCTOU fallback race across `rizzdb-lsm`, `rizzdb-index`,
`rizzdb-txn`, `rizzdb-sql`, and `rizzdb-query`, and added `final_blind_audit_p0_regressions` in
`crates/rizzdb-query/tests/fast/sql/fts.rs`. All pre-push closeout checks passed.

