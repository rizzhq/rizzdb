---
id: ISS-z736
title: "Fix Round 4 Server P0s: portal pool cap/Sync clear, Flush deadlock, COPY/bulk_load TOCTOU, portal snapshot"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-z736 — Fix Round 4 Server P0s: portal pool cap/Sync clear, Flush deadlock, COPY/bulk_load TOCTOU, portal snapshot

## Goal

Fix all confirmed Round 4 Server, pgwire, and `COPY` P0/P1 findings:
1. Single-connection `QueryMemoryPool` starvation via unbounded suspended portal retention across `Sync`: enforce a per-connection portal result memory ceiling and clear `state.portals` on `Sync` whenever `!state.in_explicit_transaction()`.
2. Extended Query deadlock on error followed by `Flush` (`'H'`): flush `ErrorResponse` immediately and honor `b'H'` while `state.skip_until_sync` is set.
3. Autocommit `COPY ... FROM STDIN` and `Database::bulk_load_with_mode` schema TOCTOU race allowing silent column-swapped data corruption: carry expected `catalog_version` and verify atomically inside the write txn / `bulk_load_try_with_mode`, returning `Error::SchemaChanged` (`40001`) on mismatch.
4. P1 hardening: snapshot the bound `StatementKind` inside `StoredPortal` so re-parsing `""` or overwriting a statement name cannot redirect a bound portal to a different SQL statement, and strip leading SQL comments before control-command dispatch in `handle_parse` and `Connection::execute`.

## Outcome

Fixed all confirmed Round 4 Server, pgwire, and `COPY` P0/P1 findings:
- **Per-connection suspended portal result ceiling & `Sync` cleanup (`crates/rizzdb-server/src/protocol.rs`):** Added `MAX_PORTAL_RESULT_BYTES_PER_CONN` (16 MiB) checked against the sum of retained `result_bytes` across all open portals on a connection before reserving from `QueryMemoryPool` or parking a suspended portal, and cleared `state.portals` on `Sync` / error whenever `!state.in_explicit_transaction()` (matching PostgreSQL Extended Query portal lifetime). Updated two pre-existing server tests (`pgwire_basic.rs`, `pgwire_extended.rs`) to wrap multi-`Sync` portal lifetime in `BEGIN`..`COMMIT`.
- **Extended Query `Flush` deadlock fix (`crates/rizzdb-server/src/protocol.rs`):** Handled `b'H'` (`Flush`) while `state.skip_until_sync` is set, flushed `ErrorResponse` immediately across all Extended Query error and panic paths, and skipped writing `Fatal` on `pgwire_write` transport failures.
- **Autocommit `COPY ... FROM STDIN` & `bulk_load` schema TOCTOU (`crates/rizzdb-txn/src/bulk_load.rs`, `crates/rizzdb-server/src/copy.rs`, `crates/rizzdb/src/lib.rs`):** Added `EngineInner::bulk_load_try_with_mode_checked` taking `expected_catalog_version: Option<CatalogVersion>` and rejecting catalog drift atomically with `Error::SchemaChanged` across initial snapshot, `commit_section`, `bulk_gate`, and every fallback helper; captured `catalog_version` in `ResolvedCopyTarget` and `Database::bulk_load_with_mode` and verified it in small-batch, bulk-load, and FK paths.
- **Portal statement snapshot & leading SQL comment stripping (`crates/rizzdb-server/src/protocol.rs`, `crates/rizzdb/src/lib.rs`):** Replaced `StoredPortal::stmt_name` with an immutable `BoundStatement` snapshot (so re-parsing `""` or closing a statement cannot redirect or break an already-bound portal across `Describe('P')` and `Execute`), and added `strip_leading_sql_comments` (handling `--` and nested `/* */` comments) before control-command dispatch in `parse_control_command`, `handle_parse`, and `Connection::execute`.
- **Verification:** Added `pgwire_round4_server_hardening` covering all five fixes across `row` and `column` storage; `scripts/check-closeout.py --pre-push` (1,531/1,531 passed) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` passed cleanly.


