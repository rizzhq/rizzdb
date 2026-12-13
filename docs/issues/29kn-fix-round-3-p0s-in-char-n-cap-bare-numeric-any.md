---
id: ISS-29kn
title: "Fix Round 3 P0s in CHAR(n) cap, bare numeric/ANY array rounding, FTS ordinal, derived/correlated aliases, and JSON ->/->> keys"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-29kn — Fix Round 3 P0s in CHAR(n) cap, bare numeric/ANY array rounding, FTS ordinal, derived/correlated aliases, and JSON ->/->> keys

## Goal

Fix all 8 confirmed Round 3 SQL & Semantics P0 findings:
1. `CHAR(n)` / `CHARACTER(n)` / `BPCHAR(n)` accepts up to `u32::MAX` (`4_294_967_295`) with no length cap, memory reservation, or cancellation check, causing a 4 GiB OOM / CPU hang DoS on `SELECT ''::char(4294967295)`.
2. Bare `::numeric` / `CAST(<decimal_literal> AS NUMERIC)` fast paths in `rizzdb-sql/src/parser.rs` default bare `NUMERIC` to `Decimal(18, 6)` and silently round literals (e.g. `1.12345678::numeric`).
3. `eval_pg_array_cmp` (`= ANY(array)` / `< ALL(array)`) rounds array elements to LHS `Decimal` scale before comparing (`1.00 = ANY('{1.004}')` returns `TRUE`).
4. `order_matches_bm25_desc` (`fts_pushdown.rs`) indexes `select.items.get(ord - 1)` without expanding `*`/`t.*` and accepts ambiguous duplicate aliases.
5. `pass_through` (`subquery.rs`) checks outer output aliases without `col.table.is_none()`, mis-resolving qualified `ORDER BY sub.a` to colliding outer aliases.
6. `flatten_derived_select` (`subquery.rs`) emits unqualified `OrderTarget::Col(inner_col)` that gets captured by colliding outer `SELECT` aliases.
7. `subst_outer_in_select` / `select_refs_outer` (`subquery.rs`) do not include inner `SELECT` aliases when resolving `ORDER BY` and `HAVING`, allowing outer columns with matching names to hijack inner aliases.
8. JSON `->` / `->>` operators route through dot-path `JSON_EXTRACT` / `JSON_TEXT`, silently splitting single object keys containing `.`, `""`, or leading `"$."` (violating `ADR-0049`).

## Outcome

Fixed all 8 confirmed Round 3 SQL & Semantics P0 findings (plus an additional hidden `flatten_derived_select` `limit_expr`/`offset_expr`/`unions` guard):
1. Added `MAX_CHAR_LEN = 65_536` and `MAX_VARCHAR_LEN = 10_485_760` in `crates/rizzdb-core/src/schema.rs`, enforced them in `ColumnTypeBound::is_valid`, `enforce_assignment`, `enforce_cast`, and `crates/rizzdb-sql/src/parser.rs::parse_optional_type_len` (including >`u64::MAX` integer tokens returning `InvalidParameterValue` / `22023`).
2. Added `Parser::is_bare_numeric_at` in `crates/rizzdb-sql/src/parser.rs` so `try_parse_decimal_postfix_cast` and `parse_cast_expr` preserve full untyped decimal precision on bare `::numeric` / `CAST(... AS NUMERIC)` / `pg_catalog.numeric` and fall through cleanly on array casts (`::numeric[]`).
3. Added `DataType::parse_comparison_value` in `crates/rizzdb-core/src/types.rs` (per `ADR-0026`) and used it in `eval_pg_array_cmp` (`crates/rizzdb-query/src/sql/expr_eval.rs`) so `Decimal = ANY(array)` / `ALL(array)` compares array elements at full untyped precision instead of rounding to LHS scale.
4. Fixed `order_matches_bm25_desc` in `crates/rizzdb-query/src/sql/fts_pushdown.rs` to expand `*`/`t.*` against `def.live_columns()` for ordinals and require a unique output-column match for `OrderTarget::Col`.
5. Guarded `pass_through` (`crates/rizzdb-query/src/sql/subquery.rs`) to check outer output aliases only when `col.table.is_none()`.
6. Hardened `flatten_derived_select` (`crates/rizzdb-query/src/sql/subquery.rs`) to decline flattening when `inner.limit_expr`, `inner.offset_expr`, or `inner.unions` is present, and to qualify rewritten `OrderTarget::Col` inner columns (or decline on join/duplicate outer aliases) so colliding outer aliases cannot capture them.
7. Added `select_alias_cols` in `crates/rizzdb-query/src/sql/subquery.rs` and used it in `select_refs_outer` and `subst_outer_in_select` for `OrderTarget::Col`, bare `GROUP BY` columns, and `HAVING` so outer columns never hijack inner `SELECT` aliases.
8. Added `json_field_raw` and `json_field_text` in `crates/rizzdb-core/src/json.rs`, updated `fuse_json_step` in `crates/rizzdb-sql/src/parser.rs` to emit exact single-key `JSON_FIELD` / `JSON_FIELD_TEXT` whenever a `->`/`->>` key is empty, contains `.`, or is non-literal (preserving safe plain-key fusion and JSON bitmap / shredded-subcolumn pushdowns), and wired evaluation + type/param inference across `expr_eval.rs` and `describe.rs`.
- Added regression tests `sql_char_cap_bare_numeric_any_aliases_and_json_field_keys` (`crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`) and `fts_order_by_ordinal_with_wildcard_and_ambiguous_alias` (`crates/rizzdb-query/tests/fast/sql/fts.rs`).
- Verified with `scripts/check-closeout.py --pre-push` (1,528/1,528 tests passed) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.

