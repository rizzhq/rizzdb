---
id: ISS-kr0f
title: "Fix Round 16 SQL semantics P0 & P1s: STRING_AGG_DISTINCT correlation, ungrouped correlated GROUP BY, TRIM/BTRIM, UNION VALUES NULL, correlated PG_CAST_ARRAY, mixed-numeric ANY/ALL, grouped-join resolution, and subquery LIMIT/OFFSET"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-kr0f — Fix Round 16 SQL semantics P0 & P1s: STRING_AGG_DISTINCT correlation, ungrouped correlated GROUP BY, TRIM/BTRIM, UNION VALUES NULL, correlated PG_CAST_ARRAY, mixed-numeric ANY/ALL, grouped-join resolution, and subquery LIMIT/OFFSET

## Goal

Independent Red-Team Round 16 (Domain 3: SQL & Semantics) identified 1 P0 and 7 P1 defects across
`crates/rizzdb-query/src/sql/`:

1. **[P0] `STRING_AGG(DISTINCT <correlated subquery>, delim)` silently splits groups
   (`subquery.rs`):** `collect_non_agg_corr_cols` skipped `"STRING_AGG"` but omitted
   `"STRING_AGG_DISTINCT"`, causing correlated arguments inside `STRING_AGG(DISTINCT ...)` to be
   appended to `new_group_by`.
2. **[P1] Correlated non-aggregate subquery referencing ungrouped outer columns under `GROUP BY`
   silently splits groups (`subquery.rs`):** verify every outer column referenced by a promoted
   `__corr_k` expression appears in `GROUP BY` or return `"column ... must appear in GROUP BY"`.
3. **[P1] `TRIM(s)` strips tabs/newlines/Unicode whitespace and rejects 2-arg `TRIM(s, chars)`
   (`expr_eval.rs`):** align `"TRIM"` with `"BTRIM"` (ASCII `' '` default, 1 or 2 arguments).
4. **[P1] `UNION` with multi-row `VALUES (NULL), (<non-null>)` fails type unification
   (`subquery.rs`):** `is_untyped_null_col` only checked `stmt.items[ci]` and ignored
   `stmt.unions` / branch row values.
5. **[P1] Correlated `(ARRAY(SELECT ...))::type[]` inside `WHERE`/`CASE`/`COALESCE` fails
   (`subquery.rs`):** `eval_corr_expr_lazy` evaluated `PG_CAST_ARRAY`'s `args[1]` type carrier
   into `Literal(Null)`.
6. **[P1] `ANY`/`ALL` array comparisons error on valid mixed numeric types (`expr_eval.rs`):**
   fall back to `Decimal` / `Float64` parsing and `safe_sql_cmp` when numeric `lhs` meets wider
   numeric array elements (e.g. `1 = ANY(ARRAY(SELECT 1.5))`).
7. **[P1] Grouped-join column resolution silently resolves non-existent qualified columns and
   masks ambiguous unqualified columns (`expr_eval.rs`):** canonicalize join `GROUP BY` column
   qualifiers, enforce exact `(qualifier, column)` matching for qualified refs, and reject
   ambiguous unqualified refs.
8. **[P1] Premature `lower_limit_offset` and dropped `limit_expr`/`offset_expr` break correlated
   and subquery `LIMIT`/`OFFSET` (`sql/mod.rs`, `subquery.rs`):** defer folding non-constant
   `limit_expr`/`offset_expr` (containing columns or subqueries) in `subst_select`, include them
   in `select_has_subqueries`, and materialize/evaluate them in `exec_in_virtual`,
   `exec_union_in_virtual`, and `try_exec_correlated`.

Add permanent `Lsm`+`Column` SQL regression tests covering all 8 fixes.

## Outcome

Delivered all 8 fixes plus a bonus parser fix for `ANY`/`ALL(ARRAY(SELECT ...))`:
- `crates/rizzdb-query/src/sql/subquery.rs`:
  - Excluded `"STRING_AGG_DISTINCT"` alongside `"STRING_AGG"` in `collect_non_agg_corr_cols`.
  - Added `collect_outer_refs_in_expr`/`collect_outer_refs_in_select` to reject promoted
    correlated expressions referencing ungrouped outer columns under `GROUP BY`.
  - Updated `is_untyped_null_col` in `exec_union_in_virtual` to require `stmt.unions.is_empty()`
    or all-`NULL` branch values so multi-row `VALUES (NULL), (1.5)` unifies types cleanly.
  - Preserved `PG_CAST_ARRAY` / `PG_CAST_ARRAY_NUMERIC` type-carrier arguments in
    `eval_corr_expr_lazy`.
  - Included `limit_expr`/`offset_expr` in `select_has_subqueries` and materialized/evaluated them
    via `resolve_limit_offset_in_virtual` across `exec_in_virtual`, `exec_union_in_virtual`, and
    `try_exec_correlated`.
- `crates/rizzdb-query/src/sql/mod.rs`: added `expr_is_limit_foldable` so `subst_select` defers
  non-constant `limit_expr`/`offset_expr` (containing columns or subqueries) instead of failing
  eagerly, and exposed `eval_limit_offset_expr` to `subquery.rs`.
- `crates/rizzdb-core/src/types.rs`: added `Decimal`/`Float64` numeric fallback inside
  `DataType::parse_comparison_value` (`ADR-0026`) for mixed-numeric `ANY`/`ALL` comparisons.
- `crates/rizzdb-query/src/sql/expr_eval.rs`:
  - Aligned `"TRIM"` with `"BTRIM"` (ASCII space default, 1 or 2 arguments).
  - Added `qualify_group_by_for_join`, qualifier canonicalization in `expand_group_by_aliases`,
    and `resolve_grouped_col_idx` in `validate_grouped_expr`/`finish_agg_rows` to enforce exact
    qualified matching and reject ambiguous unqualified grouped-join columns.
- `crates/rizzdb-sql/src/parser.rs`: guarded the `ARRAY[...]` literal branch in
  `parse_quantified_cmp` with `peek_next() == Some(&Token::LBracket)` so `ANY(ARRAY(SELECT ...))`
  parses cleanly through the general array-expression path.
- Added permanent `Lsm`+`Column` test
  `sql_correlated_string_agg_distinct_trim_union_values_any_group_join_and_limit_subqueries`
  (`0.049 s`) in `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`.
- Verified locally with `cargo fmt --all --check` and `scripts/check-closeout.py --pre-push`.
