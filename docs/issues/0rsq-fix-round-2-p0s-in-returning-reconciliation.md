---
id: ISS-0rsq
title: "Fix Round 2 P0s in RETURNING reconciliation, UNION pass-through/scope, FK ON UPDATE, agg ORDER BY, regex, and column cap"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-0rsq — Fix Round 2 P0s in RETURNING reconciliation, UNION pass-through/scope, FK ON UPDATE, agg ORDER BY, regex, and column cap

## Goal

Fix all confirmed Round 2 Red-Team SQL, FK, regex, numeric overflow, and column-cap findings across `rizzdb-core`, `rizzdb-sql`, and `rizzdb-query`:
1. `project_returning_rows` panics in `Column::push` on mixed-type `RETURNING` projections instead of using `reconcile_result_columns`.
2. `pass_through` in `subquery.rs` lacks a `!inner.unions.is_empty()` guard and pushes outer `WHERE` filters onto only the first branch of a `UNION`/`UNION ALL` derived table or CTE.
3. `fk::enforce_parent_update` skips `ON UPDATE` actions whenever `parent_key_exists(old_vals)` is true (breaking multi-row key shifts/swaps), skips `child_def.apply_type_bounds(&mut values)?`, and runs `check_row_foreign_keys` between sibling FKs and before self-referencing `ON UPDATE CASCADE`.
4. Correlated nested subqueries containing `UNION` call `inner_scope_tables` instead of `extend_inner_scope` in `select_refs_outer` and `subst_outer_in_select`, wiping enclosing inner scopes.
5. `finish_agg_rows` sets `eval_order_keys = false` for `OrderTarget::Col(t.a)`, causing `ORDER BY` to ignore table qualifiers and collide with SELECT aliases or fail on unprojected `GROUP BY` columns.
6. `SELECT *, *, ...` bypasses `MAX_COLUMNS = 1600` in parser, binder, and `expr_eval`.
7. `regex.rs` `~*` with non-ASCII patterns lowercases the raw pattern before parsing escape sequences, inverting `\D`/`\W`/`\S` into `\d`/`\w`/`\s`.
8. Unchecked `-i64::MIN` negation overflow in `normalize_sci_decimal` and float `ROUND` in `rizzdb-core/src/types.rs`.

## Outcome

- `crates/rizzdb-query/src/sql/mod.rs`: Replaced hand-rolled type reconciliation in `project_returning_rows` with `expr_eval::reconcile_result_columns`, enforced `MAX_COLUMNS` on `RETURNING` projections, and reordered `exec_insert`/`exec_update` to run `fk::enforce_parent_update` before checking child FKs on live rows (`txn.get`) so self-referencing `ON UPDATE CASCADE` succeeds.
- `crates/rizzdb-query/src/sql/subquery.rs`: Guarded `pass_through` against `!inner.unions.is_empty()` and dynamic `limit_expr`/`offset_expr`, refactored `select_refs_outer` and `subst_outer_in_select` to pass enclosing `(parent_quals, parent_cols)` so nested `UNION` branches preserve outer/enclosing scopes without leaking sibling branch tables, and enforced `MAX_COLUMNS` on correlated wildcard expansion.
- `crates/rizzdb-query/src/sql/fk.rs`: Kept `parent_key_exists` skip strictly for `ON UPDATE NO ACTION` (so `RESTRICT`/`CASCADE`/`SET NULL` handle multi-row key shifts/swaps), added numeric coercion and `child_def.apply_type_bounds` on cascaded rows, and deferred `check_row_foreign_keys` across sibling FKs in both `enforce_parent_delete` and `enforce_parent_update`.
- `crates/rizzdb-query/src/sql/expr_eval.rs`: Enabled `eval_order_keys` for all grouped `ORDER BY` clauses in `finish_agg_rows`, added table-qualifier validation in `resolve_col`, and enforced `MAX_COLUMNS` in `infer_empty_meta`.
- `crates/rizzdb-sql/src/{parser.rs, binder.rs}` and `crates/rizzdb-query/src/sql/{fts_pushdown.rs, json_pushdown.rs, vec_expr.rs}`: Enforced `MAX_COLUMNS` across parser `SELECT`/`RETURNING` lists, binder wildcard projection, and pushdown/vectorized paths.
- `crates/rizzdb-query/src/sql/regex.rs`: Removed raw pattern pre-lowercasing in `compile_regex` and added `Parser::push_literal` Unicode case folding so `\D`/`\W`/`\S` escapes remain intact under `~*` with non-ASCII patterns.
- `crates/rizzdb-core/src/types.rs`: Used `unsigned_abs()` in `normalize_sci_decimal` and float `ROUND` to avoid `-i64::MIN` overflow panics.
- Verified with comprehensive regression tests (`sql_round2_*`), `scripts/check-closeout.py --pre-push`, and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
