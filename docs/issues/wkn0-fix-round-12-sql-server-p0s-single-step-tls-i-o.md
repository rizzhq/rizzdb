---
id: ISS-wkn0
title: "Fix Round 12 SQL/server P0s: single-step TLS I/O timeouts, CREATE TABLE column/constraint caps & O(K) unique naming"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-wkn0 — Fix Round 12 SQL/server P0s: single-step TLS I/O timeouts, CREATE TABLE column/constraint caps & O(K) unique naming

## Goal

Fix all three confirmed Round 12 SQL/Semantics and Server/pgwire P0 defects plus adjacent P1/P2 hygiene issues:

1. **Single-step TLS I/O honoring `shutdown`, `cancel`, and all wall-clock deadlines (`crates/rizzdb-server/src/wire.rs`):** `rustls::StreamOwned` (`Stream::prepare_read`, `Stream::flush`) and `ServerConnection::complete_io` run unbounded internal I/O loops that never return to `ClientStream` while an unauthenticated or authenticated TLS peer sends 0-byte TLS 1.3 `ApplicationData` records every 50 ms or 1-byte slow-drip fragmented `ClientHello` / records — bypassing `auth_timeout`, `idle_in_transaction_timeout`, `frame_timeout`, and permanently hanging `ServerHandle::shutdown()`. Replace `StreamOwned` with `Transport::Tls { conn: Box<ServerConnection>, sock: TcpStream }` driven one syscall at a time across `upgrade_tls`, `Transport::read`, `write_all_checked`, and `flush_inner_checked`, checking `shutdown`, `cancel`, and `Instant::now() >= deadline` on every iteration (including `Ok(n)` progress in `write_all_checked`, fixing the plain-TCP slow-reader P1 too).
2. **`CREATE TABLE` column/constraint bounds and panic-free conversion (`crates/rizzdb-sql/src/parser.rs`, `crates/rizzdb-query/src/sql/{mod,fk}.rs`):** `parse_create` omitted `MAX_COLUMNS` (1,600) and `bump_nodes(1)`, performed an $O(N^2)$ `columns.iter().any(...)` duplicate check, and `prepare_create_table_ddl` / `resolve_create_table_fks` / `build_table_constraints` executed `u16::try_from(pos).expect("columns fit in u16")` before `TableDef::validate`, panicking the process on `> 65,535` columns. Enforce `MAX_COLUMNS` and `MAX_TABLE_CONSTRAINTS` (1,600) with $O(1)$ `HashSet` duplicate detection and `bump_nodes(1)` in `parse_create`, and replace all panicking `.expect("columns fit in u16")` calls with checked `Result<ColumnId>` conversions and $O(1)$ column maps.
3. **$O(K)$ unnamed `UNIQUE` constraint naming (`crates/rizzdb-query/src/sql/mod.rs`):** Repeated unnamed `UNIQUE` constraints (`CREATE TABLE t (a BIGINT UNIQUE UNIQUE ...)`) triggered an uncancellable $O(K^3)$ linear scan (`while resolved_uniques.iter().any(...)`). Replace with `HashSet<String>` + per-base counter `HashMap<String, usize>` (exact naming parity in $O(K)$ time) plus `check_cancel()?`.
4. **Adjacent P2 hygiene:** Wrap `stream.set_cancel_flag(...)` in an RAII drop guard in `crates/rizzdb-server/src/protocol.rs` so panics cannot leave a stale cancel flag attached, and add periodic `check_cancel()?` in `apply_distinct_and_offset` (`crates/rizzdb-query/src/sql/mod.rs`).

When this issue closes, permanent regression tests verify TLS 1.3 zero-length `ApplicationData` flood and slow-drip `ClientHello` hit `auth_timeout` and never hang `ServerHandle::shutdown()`, `CREATE TABLE` > `MAX_COLUMNS` and repeated `UNIQUE` constraints fail cleanly in milliseconds, and all closeout checks and CI workflows pass.

## Outcome

Fixed all three confirmed Round 12 SQL/Semantics and Server/pgwire P0 defects plus adjacent P1/P2 hygiene issues:

1. **Single-step TLS I/O (`crates/rizzdb-server/src/wire.rs`):** Replaced `rustls::StreamOwned` and `ServerConnection::complete_io` with `Transport::Tls { conn: Box<ServerConnection>, sock: TcpStream }` driven one syscall at a time across `upgrade_tls`, `Transport::read`, `write_all_checked`, and `flush_inner_checked`. Every read/write step now checks `shutdown`, `cancel`, and `Instant::now() >= deadline` (including after `Ok(n)` progress in `write_all_checked`, fixing plain-TCP slow-reader timeouts as well), and `Transport::read` returns `WouldBlock` immediately when a TLS record produces 0 plaintext bytes (fragmented records, 0-byte TLS 1.3 `ApplicationData`, `KeyUpdate`) so `connection_timeout`, `idle_in_transaction_timeout`, `frame_timeout`, and `ServerHandle::shutdown()` always fire promptly.
2. **`CREATE TABLE` bounds & panic-free column resolution (`crates/rizzdb-sql/src/{parser,lib}.rs`, `crates/rizzdb-query/src/sql/{mod,fk}.rs`):** Added `MAX_TABLE_CONSTRAINTS = 1_600`, enforced `MAX_COLUMNS` and `MAX_TABLE_CONSTRAINTS` with $O(1)$ `HashSet` duplicate detection and `bump_nodes(1)` throughout `parse_create`, and replaced all six `.expect("columns fit in u16")` calls across `prepare_create_table_ddl`, `build_table_constraints`, and `resolve_create_table_fks` with checked `Result<ColumnId>` conversions and $O(1)$ column maps.
3. **$O(K)$ unnamed `UNIQUE` naming (`crates/rizzdb-query/src/sql/mod.rs`):** Replaced the $O(K^3)$ `while resolved_uniques.iter().any(...)` scan with `HashSet<String>` + per-base counter `HashMap<String, usize>` plus `crate::budget::check_cancel()?`, preserving exact naming parity in $O(K)$ time.
4. **Adjacent P2 hygiene:** Added `CancelFlagGuard` RAII drop guard in `crates/rizzdb-server/src/protocol.rs` around `stream.set_cancel_flag(...)` so panics cannot leave stale cancel flags attached, and added periodic `check_cancel()?` every 4,096 rows in `apply_distinct_and_offset`.

Verification: Permanent tests in `crates/rizzdb-server/tests/suite/pgwire_extended.rs` (`tls_slow_drip_handshake_and_post_handshake_records_obey_auth_timeout_and_shutdown`, `create_table_column_and_constraint_caps_and_linear_unique_naming`), no-TLS builds (`rizzdb` and `rizzdb-server --no-default-features`), `scripts/check-closeout.py --pre-push` (1559/1559 passed), `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, and `scripts/records.py check` all green.


