---
id: ISS-mj8g
title: "Fix Round 11 P0s: row filter DataType validation, Roaring/FTS sidecar validation & caps, canonical Decimal::to_f64, cancellable LIKE"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-mj8g — Fix Round 11 P0s: row filter DataType validation, Roaring/FTS sidecar validation & caps, canonical Decimal::to_f64, cancellable LIKE

## Goal

Fix all 5 confirmed Round 11 P0 findings structurally across storage, indexes, and SQL execution (plus 3 clean adjacent P1/P2 fixes):
1. **Row-primary `.run` filter `DataType` validation (`crates/rizzdb-log/src/codec.rs`)**: validate that on-disk row-slot value tags match each `RowSlotFilter`'s declared `DataType` before calling `matches_physical` / `matches_value` in `eval_walked_row_filters` (matching `push_walked_value`), returning `Err(...)` (`Error::StorageCorrupted`) instead of panicking in `Value::from_physical` or silently reinterpreting `Int64` as `Date`/`Timestamp`/`Decimal`.
2. **Strict portable Roaring validation across all sidecar decoders (`crates/rizzdb-index/src/{lib,json_bitmap,fts/disk,file,pbitmap}.rs`)**: add a shared `validate_and_deserialize_roaring` validator enforcing valid cookies, strictly ascending unique container keys, non-empty run containers (`n_runs > 0`) with valid non-overlapping runs matching `card_m1 + 1`, exact offsets, and exact byte length across `.jbm`, `.fts`, `.idx`, and `PBitmap::set_chunk_bytes`, and remove the panicking `expect("ascending ids")` fallback in `Candidates::from_u32`.
3. **Decode size caps & cache bounds for `.fts` sidecars (`crates/rizzdb-index/src/fts/{mod,disk}.rs`, `crates/rizzdb-txn/src/fts.rs`)**: cap `sparse_doc_lengths`, `dict_index_len`, `dict_block_len`, `posting_blob_len`, `positions_blob_len`, and total `.fts` file size before allocating/reading, and make `BoundedCache::insert` skip entries larger than `max_bytes`.
4. **Canonical `Decimal::to_f64` (`crates/rizzdb-core/src/types.rs`)**: canonicalize `Decimal::to_f64()` via `canonical_key()` (stripping trailing fractional zeros) so `try_coerce_cmp_literal`, `CAST`, `INSERT`, and `sql_cmp_mixed`/`sql_order_cmp`/`sql_set_eq` agree bit-for-bit on high-scale decimals like `0.100000000000000000000000`.
5. **Cooperative cancellation across ALL `LIKE` paths (`crates/rizzdb-core/src/{lib,like}.rs`, `crates/rizzdb-query/src/{budget,kernels,rewrite,join,exec,sql/vec_expr}.rs`, `crates/rizzdb-lsm/src/colscan/mod.rs`)**: add a zero-allocation thread-local cancel hook in `rizzdb-core` wired to `QueryControl` (with latched cancellation state), poll it inside `LikePattern::matches`/`find_token_segment`/`match_token_segment_at` every 4096 char ops (plus fast first/last literal pre-check), and propagate `Error::QueryCancelled` across columnar pushdown, batch kernels, vectorized expressions, planner constant-folding, joins, and row-scan filters.
6. **Adjacent P1/P2 hygiene**: exact post-folding case sensitivity in `CREATE TABLE` PK nullability (`crates/rizzdb-sql/src/parser.rs`), `one_container_of_key_zero` enforcement in `PBitmap::set_chunk_bytes`, and `Value::pg_text` parity with `write_pg_text` (`crates/rizzdb-core/src/types.rs`).

## Outcome

- **Row-primary `.run` filter `DataType` validation** (`crates/rizzdb-log/src/codec.rs`): added `RowSlotFilter::expected_type()` and validated every on-disk row-slot tag/value against the filter's declared `DataType` before evaluating `matches_physical` or `matches_value` in `eval_walked_row_filters` (matching `push_walked_value`). Verified in `eval_walked_row_filters_rejects_physical_and_logical_type_mismatches`.
- **Strict portable Roaring validation across all sidecars** (`crates/rizzdb-index/src/{lib,json_bitmap,fts/disk,file,pbitmap}.rs`): added shared `validate_and_deserialize_roaring` rejecting invalid cookies, unsorted/duplicate container keys, empty run containers (`n_runs == 0`), overlapping/out-of-range runs, mismatched offsets, and trailing bytes across `.jbm`, `.fts`, `.idx`, and `PBitmap::set_chunk_bytes`, and removed the panicking `expect("ascending ids")` in `Candidates::from_u32`. Verified in `validate_roaring_rejects_empty_run_and_unsorted_or_duplicate_keys`.
- **FTS sidecar decode size caps & cache bounds** (`crates/rizzdb-index/src/fts/{mod,disk}.rs`): enforced `MAX_FTS_FILE_LEN`, `MAX_SPARSE_DOC_LENGTHS`, `MAX_DICT_INDEX_LEN`, `MAX_DICT_BLOCK_LEN`, `MAX_POSTING_BLOB_LEN`, and `MAX_POSITIONS_BLOB_LEN` before reading/allocating, and made `BoundedCache::insert` skip entries exceeding `max_bytes`. Verified in `fts_open_reader_enforces_section_caps_and_bounded_cache_bounds`.
- **Canonical `Decimal::to_f64`** (`crates/rizzdb-core/src/types.rs`): canonicalized `Decimal::to_f64()` via `canonical_key()` (and deduplicated `canonical_dec_to_f64`) so binder coercion, `CAST`, `INSERT`, and `sql_cmp_mixed`/`sql_order_cmp`/`sql_set_eq` agree bit-for-bit on high-scale decimals with trailing zeros.
- **Cooperative cancellation across all `LIKE` execution paths** (`crates/rizzdb-core/src/{lib,like}.rs`, `crates/rizzdb-lsm/src/colscan/mod.rs`, `crates/rizzdb-query/src/{budget,kernels,operators,exec,join,join/lookup,plan/mod,lib,reader,facets/{plan,bitmap_exec,sort_rows},sql/{mod,vec_expr,json_pushdown,subquery}}.rs`): added a zero-allocation thread-local `QueryCancelHook` in `rizzdb-core` wired into `QueryControl` (with latched cancellation state), added fine-grained 4096-op cancellation polling + O(N) endpoint pre-check in `LikePattern`, and propagated `Error::QueryCancelled` across columnar pushdown, batch kernels, vectorized expressions, planner constant-folding, joins, and row-scan filters. Verified across `Lsm` and `Column` storage in `round_eleven_canonical_decimal_to_f64_cancellable_like_and_case_sensitive_pk`.
- **Adjacent P1/P2 hygiene**: enforced exact post-folding case sensitivity in `CREATE TABLE` PK nullability (`crates/rizzdb-sql/src/parser.rs`, ADR-0058), aligned `Value::pg_text` with `write_pg_text` (`crates/rizzdb-core/src/types.rs`), and guaranteed single-key-0 chunks in `PBitmap::set_chunk_bytes` via strict ascending-key Roaring validation.
- **Verification**: `scripts/check-closeout.py --pre-push` (1551/1551 nextest ci tests, fmt, clippy, xtask check-disallowed, records check) and `cargo doc --workspace --no-deps` passed with zero warnings.
- **ADR**: none (bug fixes and enforcement of existing storage corruption, sidecar bounds, numeric equality, and query cancellation contracts).
- **Friction / suggestions**: none.


