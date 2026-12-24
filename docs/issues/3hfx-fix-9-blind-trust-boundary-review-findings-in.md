---
id: ISS-3hfx
title: "Fix 9 blind trust-boundary review findings in server-ops and embedded facade"
status: done
priority: P0
milestone: MS-0024
depends: []
created: 2026-12-24
closed: 2026-12-24
---

# ISS-3hfx — Fix 9 blind trust-boundary review findings in server-ops and embedded facade

## Goal

Resolve all 9 confirmed findings (1 P0, 7 P1, 1 P2) from the independent blind adversarial trust-boundary review (`ADR-0105`, `MS-0024` EC-2c) recorded in `docs/reviews/2026-12-24-blind-trust-boundary-audit.md` across `crates/rizzdb-server/`, `crates/rizzdb/`, and `crates/rizzdb-query/src/session.rs` as a class with regression tests.

## Outcome

Fixed all 9 blind review findings and verified with targeted regression tests and full pre-push closeout:
1. **P0 `COPY FROM STDIN` `QueryMemoryPool` metering & zero-alloc drain (`wire.rs`, `copy.rs`):** Added `try_drain_message_poll` (stack-buffer drain) for `CopyWireIter::drain_until_done` and switched `CopyWireIter::next` to `try_read_message_metered(..., self.query_pool)`, propagating `frame.oom` (`53200`) while keeping wire framing synchronized (`copy_from_stdin_meters_large_frames_and_drains_without_oom_bypass`).
2. **P1 RFC 5929 `tls-server-end-point` OID check (`scram.rs`, `lib.rs`):** Parsed X.509 DER `signatureAlgorithm` OID in `tls_server_end_point_hash`; returns `Some(sha256(cert))` only for MD5/SHA-1/SHA-256-signed certificates and `None` otherwise so `SCRAM-SHA-256-PLUS` is never advertised with a mismatched hash (`rfc5929_tls_server_end_point_hash_respects_signature_oid`).
3. **P1 Parse/Describe/Simple/StreamingPortal timeout, cancel & disconnect parity (`extended.rs`, `simple.rs`, `portal_stream.rs`):** Wired `session_statement(state, deadline)` into `handle_parse`, `describe_bound_statement`, and `execute_simple_statement`, and passed `build_disconnect_hook(state)` into `StreamingPortal::try_start`.
4. **P1 `handle_bind` error propagation (`extended.rs`):** Propagate `Error::MemoryBudgetExceeded` and `Error::QueryCancelled` from `describe_statement_with_params` instead of swallowing them.
5. **P1 Two-phase `SIGTERM` drain TOCTOU race (`protocol/conn.rs`):** Re-check `runtime.phase() != ShutdownPhase::Running` after `try_acquire_active()`, dropping the guard and returning `57P01` if drain began concurrently.
6. **P1 HTTP ops/metrics header drain (`crates/rizzdb-server/src/lib.rs`):** Drain full HTTP request headers up to `\r\n\r\n` / `\n\n` (capped at 4 KiB) before writing responses (`http_ops_drains_multiline_headers_cleanly`).
7. **P1 Embedded `Connection` GUC parity (`crates/rizzdb/src/lib.rs`):** Track `default_statement_timeout` for `RESET`/`RESET ALL`/`DISCARD ALL`, treat `SET LOCAL` outside an explicit transaction as a validated no-op, enforce `25P02` aborted-transaction checks before GUC SQL, strip leading SQL comments, and support `TIME ZONE`, `NAMES`, and `SHOW TRANSACTION ISOLATION LEVEL` (`connection_guc_reset_local_aborted_and_pg_forms_match_pgwire`).
8. **P1 Embedded facade `prepare_sql_with` & FK `bulk_load`/`insert_rows` bounds (`crates/rizzdb/src/lib.rs`):** Wired `prepare_sql_with(sql, &self.statement())` across `Database`/`Connection`, enforced `statement.check_now()` across `bulk_load` FK path and `insert_rows` fast path, metered `deferred_rows` against `query_pool`, and deduplicated `insert_constrained_rows` (raising `server-ops` `Det-Struct` to `7.2`, max file `1,362` LOC).
9. **P2 Shadowed `default_transaction_read_only` arm (`crates/rizzdb-query/src/session.rs`):** Removed the shadowed earlier match arm so all PostgreSQL boolean aliases (`no`, `f`, `default`) are accepted and invalid values return `22023` (`InvalidParameterValue`).
