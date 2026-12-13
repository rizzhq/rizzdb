---
id: ISS-be14
title: "Fix Round 5 Storage, CHECK-rewriting, and SQL flattening P0s"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-be14 — Fix Round 5 Storage, CHECK-rewriting, and SQL flattening P0s

## Goal

Fix all confirmed Round 5 Storage, `CHECK`-rewriting, and SQL flattening P0 findings (plus adjacent P1 hardening):
1. `RunHandle::open_format` (`crates/rizzdb-lsm/src/run/handle.rs`): replace unchecked `u64` additions (`index_offset + index_len`, `filter_offset + filter_len`) with `checked_add` so crafted `.run` footers return `Error::StorageCorrupted` without panicking, and validate `Zone` bounds (`min <= max`, `nulls <= puts`, nullability) at open time in `Zone::decode` / `GroupMeta::decode`.
2. `CHECK` constraint rewriting on `ALTER TABLE RENAME/DROP COLUMN` (`crates/rizzdb-core/src/schema.rs`): synchronize `is_reserved_non_column_keyword` and `is_check_sql_keyword` with `rizzdb-sql`'s niladic functions (`CURRENT_DATE`, `CURRENT_TIMESTAMP`, `CURRENT_USER`, `SESSION_USER`, `CURRENT_SCHEMA`) and `TRIM`/`UNKNOWN` keywords, and recognize 3-part schema-qualified `schema.table.col` references; also guard `Txn::index_capture` against staged virtual `IndexId`s.
3. Derived-table / single-use CTE flattening (`crates/rizzdb-query/src/sql/subquery.rs`): bail out to materialization when `GROUP BY` or `HAVING` references an outer `SELECT` alias so hidden or renamed base-table columns cannot hijack resolution, and reject ambiguous duplicate output aliases in `pass_through` `ORDER BY`.

## Outcome

Fixed all confirmed Round 5 Storage, `CHECK`-rewriting, and SQL flattening P0 findings (plus adjacent P1 hardening):
- **Storage `.run` footer overflow & open-time zone sanity (`crates/rizzdb-lsm/src/run/handle.rs`, `colblock.rs`, `group.rs`):** Replaced unchecked `u64` additions in `RunHandle::open_format` (`index_offset + index_len`, `filter_offset + filter_len`) with `checked_add`, rejected inverted `min > max` zones in `Zone::decode`, and validated `zone.nulls <= puts`, `(zone.nulls == puts) == zone.min.is_none()`, and `!spec.nullable => zone.nulls == 0` in `GroupMeta::decode`.
- **`CHECK` rewriting & staged index guard (`crates/rizzdb-core/src/schema.rs`, `crates/rizzdb-txn/src/index/read.rs`):** Added `CURRENT_SCHEMA` to `is_check_sql_keyword`, added all five niladic SQL functions (`CURRENT_DATE`, `CURRENT_SCHEMA`, `CURRENT_TIMESTAMP`, `CURRENT_USER`, `SESSION_USER`) plus `LEADING`/`TRAILING`/`BOTH`/`UNKNOWN` to `is_reserved_non_column_keyword`, recognized 3-part schema-qualified `public`/`pg_catalog`/`information_schema.table.col` paths in `check_column_token_spans`, and guarded `Txn::index_capture` against staged virtual `IndexId`s.
- **Derived-table / CTE flattening & `pass_through` (`crates/rizzdb-query/src/sql/subquery.rs`):** Stopped leaving unexpanded outer `SELECT` alias tokens in `flatten_derived_select` `GROUP BY` / `HAVING` (bailing out to materialization so hidden or renamed base-table columns cannot hijack resolution), and rejected ambiguous duplicate outer output names in `pass_through` `ORDER BY`.
- **Verification:** Added `footer_offset_overflow_is_rejected_without_panic` and `round5_check_niladic_and_flatten_derived_hardening` across `row` and `column` storage; `scripts/check-closeout.py --pre-push` (1,533/1,533 passed) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` passed cleanly.


