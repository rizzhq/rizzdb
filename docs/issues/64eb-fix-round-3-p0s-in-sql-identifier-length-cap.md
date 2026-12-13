---
id: ISS-64eb
title: "Fix Round 3 P0s in SQL identifier length cap, prepared cached_desc memory accounting, and pgwire i32 message framing"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-64eb — Fix Round 3 P0s in SQL identifier length cap, prepared cached_desc memory accounting, and pgwire i32 message framing

## Goal

Fix all confirmed Round 3 Server, Lexer, and Wire-Framing P0 and P1 findings:
1. Unbounded quoted identifier lengths in `rizzdb-sql/src/lexer.rs` allow a single 16 MiB SQL query with 1,600 `*` items to amplify into multi-GiB `RowDescription` allocations (bypassing `QueryMemoryPool`) and trigger an `i32` length overflow panic in `wire::write_msg` (`crates/rizzdb-server/src/wire.rs:693`).
2. `handle_parse` and `describe_statement_with_params` (`crates/rizzdb-server/src/protocol.rs`) do not account for `prepared.param_count()` or cached `cached_desc` memory in `state.statements_bytes` / `MAX_PREPARED_BYTES_PER_CONN`, allowing `SELECT $32767` x 256 statements or wildcard `Describe` to permanently retain tens to hundreds of MiB per connection outside `QueryMemoryPool`.
3. P1/P2 hardening: shrink `SessionState::row_scratch` after large rows, reject `--user` without any password source at CLI startup instead of silently disabling auth, and forbid CR/LF for `COPY` `QUOTE`/`ESCAPE` options.

## Outcome

Fixed all Round 3 Server, Lexer, and Wire-Framing P0/P1 findings:
- Capped both quoted and unquoted SQL identifier lengths to `MAX_IDENT_BYTES = 256` in `crates/rizzdb-sql/src/lexer.rs`, eliminating multi-GiB `RowDescription` amplification from oversized identifiers.
- Replaced `.expect("wire message fits in i32")` in `crates/rizzdb-server/src/wire.rs::write_msg` with an explicit `io::ErrorKind::InvalidData` error and shrank `SessionState::row_scratch` back to `64 KiB` after sending oversized rows.
- Updated `handle_parse` and `describe_statement_with_params` in `crates/rizzdb-server/src/protocol.rs` to account for `prepared.param_count()` and cached `cached_desc` memory in `state.statements_bytes` / `MAX_PREPARED_BYTES_PER_CONN`, meter `Describe` allocations against `QueryMemoryPool`, and drop stale `cached_desc` when re-caching would exceed the per-connection budget.
- Hardened `crates/rizzdb-server/src/copy.rs` to forbid CR/LF for `COPY` `QUOTE`/`ESCAPE` options and `crates/rizzdb-server/src/bin/rizzdb-server.rs` to exit fast when `--user` is provided without any password source.
- Added regression test `pgwire_ident_length_prepared_param_budget_and_copy_crlf` in `crates/rizzdb-server/tests/suite/pgwire_basic.rs`.
- Verified with `scripts/check-closeout.py --pre-push` (1,526/1,526 tests passed) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.

