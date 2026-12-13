---
id: ISS-wt36
title: "Fix Round 6 SQL and Server P0s: JSON double-strip, DML/RETURNING budget, split/control/lexer amplification"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-wt36 — Fix Round 6 SQL and Server P0s: JSON double-strip, DML/RETURNING budget, split/control/lexer amplification

## Goal

Fix all confirmed Round 6 SQL and Server P0 findings (plus adjacent P1 hardening):
1. Repeated `"$."` prefix stripping in JSON pushdown, shredded subcolumns, and JSON facets (`crates/rizzdb-core/src/json.rs`, `crates/rizzdb-lsm/src/encoding/json_shred.rs`, `crates/rizzdb-query/src/sql/json_pushdown.rs`, `crates/rizzdb-query/src/facets/bitmap_exec.rs`): introduce explicit already-normalized JSON extraction entry points so `"$."` is stripped at most once from SQL path literals and paths like `'$.$.a'` match identically across scalar eval, row/column pushdown, shredded subcolumns, and facets.
2. Unbounded memory allocation bypassing `QueryMemoryPool` and missing cancellation in `RETURNING` and DML/FK loops (`crates/rizzdb-query/src/sql/{mod,fk}.rs`): meter `project_returning_rows`, `exec_insert`/`exec_update`/`exec_delete` buffers, and keyless/FK scans against `QueryMemoryPool`, poll `budget::check_cancel()`, and replace O(N²) `deleted_keys.contains` with a hash set.
3. Single-message memory amplification in `split_statements`, `parse_control_command`, and `lexer::tokenize_spanned` (`crates/rizzdb-server/src/protocol.rs`, `crates/rizzdb-sql/src/lexer.rs`, `crates/rizzdb-query/src/sql/mod.rs`): return borrowed `&str` slices from `split_statements` with a per-query statement cap and `QueryMemoryPool` metering, inspect only the first keyword in `parse_control_command` without uppercasing/splitting multi-megabyte SQL, enforce `MAX_TOKENS` (and `QueryMemoryPool`-derived dynamic token ceiling) inside `tokenize_spanned`, and run `handle_parse` parsing under `QueryMemoryPool`.
4. P1 hardening: reject missing `--password`/`--password-file` values in `rizzdb-server` CLI with exit code 2, fix `Connection::query` `EXPLAIN` mismatch, and join `metrics_thread` if `accept_thread` spawn fails.

## Outcome

Fixed all confirmed Round 6 SQL and Server P0 findings and adjacent P1 hardening across `rizzdb-core`, `rizzdb-lsm`, `rizzdb-sql`, `rizzdb-query`, `rizzdb`, and `rizzdb-server`:
- **Single-strip JSON path normalization:** Added `json_extract_normalized_path`, `json_extract_normalized_scalar`, and `json_extract_normalized_typed` in `rizzdb-core::json`, updated `JsonPathFilter::matches` and `JsonPathProj::eval` to use them, removed all redundant `strip_prefix("$.")` calls in `rizzdb-lsm::encoding::json_shred`, and updated `json_pushdown`, `expr_eval`, and `facets::bitmap_exec` to evaluate already-normalized paths without re-stripping `"$."`.
- **DML, `RETURNING`, and FK memory metering & cancellation:** Added `budget::remaining_bytes()` and `budget::row_values_bytes()`, metered `project_returning_rows`, `exec_insert`, `exec_update`, `exec_delete`, `keys_matching`, `row_ids_matching_keyless`, and FK child scans/cascades against `QueryMemoryPool` with `budget::check_cancel()`, and replaced O(N²) `deleted_keys.contains` in `fk::enforce_parent_delete` with a `HashSet`.
- **Server & lexer single-message amplification bounds:** Rewrote `split_statements` in `rizzdb-server::protocol` to return borrowed `&str` slices capped at `MAX_STATEMENTS_PER_SIMPLE_QUERY = 4_096`; rewrote `parse_control_command` to peek only the first ASCII keyword with zero heap allocation on normal SQL and cap control command lengths (`16 KiB`, `256 KiB` for `COPY`); added `MAX_TOKENS = 524_288` and `parse_sql_with_token_limit` in `rizzdb-sql`, dynamically tightened from `budget::remaining_bytes() / 64` in `rizzdb-query::prepare_sql`, and executed `prepare_sql` under `QueryMemoryPool` in both Simple Query and Extended Query `Parse`.
- **P1 hardening:** Rejected dangling `--password` / `--password-file` CLI flags with exit code 2 in `rizzdb-server`, returned `"QUERY PLAN"` `QueryRows` for `SqlResult::Explain` in `Connection::query` / `Connection::query_prepared`, and signaled shutdown + joined `metrics_thread` when `accept_thread` spawn fails in `Server::start`.
- **Verification:** Added permanent regression tests (`json_dollar_key_single_strip_parity_and_dml_returning_memory_budget_and_conn_explain` across Row & Column storage, `pgwire_rejects_simple_split_control_and_lexer_amplification_under_pool`, and `MAX_TOKENS` coverage in `rizzdb-sql`). Passed `scripts/check-closeout.py --pre-push` (1539/1539 tests, `fmt`, `clippy`, `xtask`, `records.py`) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.


