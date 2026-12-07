---
id: ISS-0138
title: "Pgwire IN-list lookup and statement-cache overhead reduction"
status: done
priority: P2
milestone: MS-0014
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0138 — Pgwire IN-list lookup and statement-cache overhead reduction

## Goal

- In Probe B ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), `SELECT id, title,
  price_cents FROM products WHERE id IN (<50 literal ids>)` over pgwire takes `2.14–2.19 ms` on
  RizzDB vs `0.68 ms` on PostgreSQL 16 (3.1× slower) and `1.24 ms` on MySQL 8.4 (1.7× slower),
  despite RizzDB beating both engines on single-key point reads (`0.36` vs `0.46–0.48 ms`).
- Profile the parse/bind/batch-lookup/pgwire-encode breakdown for 10–100 key `IN` lists (complementing
  `ISS-0108` for huge lists) and close the gap toward PostgreSQL (`<1.0 ms` p50).

## Outcome

- Root-caused the pgwire multi-row and `IN`-list latency gap across four layers:
  1. **Unbuffered `ClientStream` I/O (`crates/rizzdb/src/server/wire.rs`):** every `write_msg`
     issued 3 separate unbuffered `write()` syscalls on a `TCP_NODELAY` socket (160+ TCP packets
     per 50-row query), and every `try_read_message` issued 3 `read()` syscalls. Added internal
     8 KiB read and 16 KiB write buffers to `ClientStream`, flushed at protocol sync points and
     across TLS upgrades.
  2. **Zero-allocation streaming row encoding (`crates/rizzdb-core/src/types.rs`,
     `crates/rizzdb/src/server/wire.rs`, `crates/rizzdb/src/server/protocol.rs`):** added
     `Value::write_pg_text` / `Value::write_pg_binary`, stored `ResultSet` directly in
     `PortalResult::Rows` (eliminating `ResultSet::to_rows()`), and streamed rows via
     `write_row_view` into a session-reusable `row_scratch` buffer.
  3. **Statement cache & zero-copy `Bind` (`crates/rizzdb/src/server/protocol.rs`,
     `crates/rizzdb-txn/src/lib.rs`):** wrapped `PreparedSql` in `Arc` (eliminating per-execute
     AST clones), borrowed raw parameter slices directly from the wire buffer, skipped
     `describe()` when a `Bind` has zero parameters, and cached statement descriptions per
     `CatalogVersion` (invalidated automatically on DDL via `Engine::catalog_version()`).
  4. **Primary-key `IN`-list fast path (`crates/rizzdb-query/src/sql/mod.rs`):** added
     `SelectFastPath::PkInList` (`analyze_pk_in_list` / `try_exec_pk_in_list`), routing
     single-table `WHERE pk IN (...)` / equality `OR`-trees directly to `get_many_by_pk_batch`
     without AST substitution, binder, optimizer, or planner overhead (up to `MAX_POINT_KEYS`).
- Measured (local release `rizzdb-server` over localhost TCP with `psycopg`, 50k `products` +
  50k `orders`, row storage, 200 ops after 20 warmups):
  - `pk_point` (1 row): `0.405 ms → 0.256 ms` p50 (**1.58×** faster; PG 16 `0.46 ms`).
  - `in_10_literal` (10 rows): `0.645 ms → 0.273 ms` p50 (**2.36×** faster).
  - `in_50_literal` (50 rows): `2.058 ms → 0.651 ms` p50 (**3.16×** faster; beats PG 16 `0.68 ms`).
  - `in_50_param` (50 rows, prepared): `2.403 ms → 0.755 ms` p50 (**3.18×** faster).
  - Generalization (`orders` 6-col `IN (50)`): `2.338 ms → 0.684 ms` p50 (**3.42×** faster).
  - Bonus E1 (`catalog_filter`, 20 rows, mixed-DESC index): `0.977 ms → 0.300 ms` p50 (column,
    beats PG 16 `0.38 ms`) and `0.998 ms → 0.510 ms` p50 (row).
- Verification: added `prepared_in_list_and_statement_cache_invalidation_on_ddl`
  (`crates/rizzdb/tests/pgwire_extended.rs`) and `pk_in_list_fast_path_matches_full_planner`
  (`crates/rizzdb-query/tests/sql.rs`); all workspace pre-push gates passed.
