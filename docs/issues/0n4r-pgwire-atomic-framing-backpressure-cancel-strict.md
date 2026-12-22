---
id: ISS-0n4r
title: "Pgwire atomic framing, backpressure cancel, strict UTF-8, shared SQL splitter, and server hardening"
status: done
priority: P1
milestone: MS-0042
depends: []
created: 2026-12-22
adrs: [ADR-0100]
closed: 2026-12-22
---

# ISS-0n4r — Pgwire atomic framing, backpressure cancel, strict UTF-8, shared SQL splitter, and server hardening

## Goal

Addresses findings 7 (`SRV-cancel-backpressure-desync`), 15 (`from_utf8_lossy` / `client_encoding`),
and 25 (server hardening, pipeline state machine, accept loop latency) of the
[2026-12-21 review](../reviews/2026-12-21-claude.md), plus sibling framing, `COPY TO STDOUT`,
and SQL-scanner defects found in our codebase audit:

1. **Atomic wire framing & backpressure cancel safety (PG `pqcomm.c` + `refs/pgwire` pattern):**
   Inspired by `refs/postgres/src/backend/libpq/pqcomm.c:1388-1508` and
   `refs/pgwire/src/tokio/server.rs:715-749`:
   - Stop signaling `CancelRequest` as `io::ErrorKind::Interrupted` in `ClientStream::check_write_abort`
     (`crates/rizzdb-server/src/wire.rs:363-372`), which `std::io::Write::write_all` silently
     retries while `write_buf.clear()` drops previously buffered bytes!
   - Mark `ClientStream` poisoned/broken whenever a flush fails mid-write so no subsequent
     `ErrorResponse` or `ReadyForQuery` can ever be written onto a half-flushed frame; close the
     connection cleanly instead.
   - Treat `COPY TO STDOUT` write errors (`"copy_out_*"` in `copy.rs:1178-1274`) as
     connection-fatal in `protocol.rs` (same as `"pgwire_write"`), fix `flush_inner_checked` TLS
     retry loop, and handle statement timeout during blocked streaming honestly (clean `57014` at
     frame boundary or documented fatal close with server log line).
2. **Extended-protocol pipeline & metadata consistency:**
   - On unknown/unsupported wire message tags (`protocol.rs:1318-1329`), set `skip_until_sync = true`
     (or close with `FATAL 08P01` matching PG), never emit a premature `ReadyForQuery`, and
     sanitize tag formatting so tag `0x00` never embeds a literal NUL byte inside `ErrorResponse`.
   - Key `cached_desc` on prepared `StatementKind::Sql` (`protocol.rs:3279-3284`) by both
     `cat_ver` and `search_path`.
   - Ignore stray `CopyData`/`CopyDone`/`CopyFail` outside `COPY` (matching PostgreSQL) without
     spurious `ReadyForQuery`.
3. **Strict UTF-8 & NUL validation (eliminate `from_utf8_lossy` on user data):**
   - Replace `String::from_utf8_lossy` on Simple Query (`protocol.rs:1178`), `read_cstr`
     (`wire.rs:792`), and startup params (`wire.rs:661, 666`) with strict UTF-8 validation
     returning SQLSTATE `22021` (`invalid_byte_sequence_for_encoding`).
   - Reject non-UTF8 `client_encoding` in the startup packet (matching explicit `SET client_encoding`)
     and reject embedded `\0` bytes in text parameters, identifiers, and GUCs.
4. **Shared SQL statement splitter/scanner from `rizzdb-sql`:**
   - Export a lightweight streaming SQL statement splitter/comment-stripper from `rizzdb-sql`
     handling `E'...'` escapes, nested `/* /* */ */` comments (rejecting unterminated comments),
     and quoted identifiers, replacing all 5 divergent hand-rolled scanners (`split_statements`,
     `strip_control_comments`, `strip_leading_sql_comments` x2, `CopySqlParser` parenthesized
     query scan) and fixing `BEGIN/*c*/` and `DEALLOCATE "my stmt"`.
5. **Server hardening & operational latency:**
   - Fail closed on empty `RIZZDB_PASSWORD=""` or empty password file (refuse to start instead of
     silently running unauthenticated; warn on `--auth-method cleartext` without `--require-tls`).
   - Replace the 10 ms non-blocking accept-loop `thread::sleep` (`lib.rs:828`) with proper
     blocking/poll accept wakeup so loopback connects take <1 ms instead of ~10 ms.
   - Add structured stderr/tracing log lines for startup recovery summary, failed logins,
     pre-auth saturation, statement timeouts, and broken-connection disconnects.

Reproducers: [`SRV-cancel-backpressure-desync.py`](../reviews/2026-12-21-claude/SRV-cancel-backpressure-desync.py),
[`SRV-auth-probes.py`](../reviews/2026-12-21-claude/SRV-auth-probes.py),
[`SRV-protocol-probes.py`](../reviews/2026-12-21-claude/SRV-protocol-probes.py).

When this closes: backpressure cancel never corrupts framing across 20+ raw-socket and `psycopg`
trials, invalid UTF-8 returns `22021`, `E'it\'s; ok'` works over Simple Query, empty secrets fail
closed, connect latency is <1 ms on loopback, and all protocol probes pass.

## Outcome

- **Atomic pgwire framing & poison-on-partial-write (`ADR-0100`):**
  - `write_msg` emits `[tag, len, payload]` in a single `write_all` call; `ClientStream::check_write_abort`
    maps `CancelRequest` to `ConnectionAborted` (never `ErrorKind::Interrupted`), eliminating
    silent `write_all` retry desync; `ClientStream` sets `broken = true` on any write/flush error
    (including the fixed TLS `sock.flush()` retry loop); and `protocol.rs` treats `pgwire_write`,
    `copy_out_*`, and `stream.is_broken()` as connection-fatal disconnects without writing
    `ErrorResponse` or `ReadyForQuery` onto a half-flushed frame.
- **Extended-query pipeline & `search_path` cache consistency:**
  - Stray `CopyData`/`CopyDone`/`CopyFail` outside `COPY` are silently ignored; unknown wire tags
    enter `skip_until_sync = true` without premature `ReadyForQuery` and use safe hex/ASCII
    formatting (`format_wire_tag`); all backend cstring emitters (including `write_row_description`)
    sanitize embedded NUL bytes via `push_cstr_sanitized`.
  - Keyed `StatementKind::Sql::cached_desc` by `(CatalogVersion, search_path)`.
- **Strict UTF-8 & embedded NUL rejection (`22021`):**
  - Added `Error::InvalidEncoding` mapped to SQLSTATE `22021` across startup packets, `read_cstr`,
    Simple Query payloads, text & binary text/JSON parameters, `COPY FROM STDIN` text/CSV fields,
    `CopyFail`, `SessionGucs`, and `rizzdb-sql`'s lexer; non-UTF8 startup `client_encoding` is
    rejected with `FATAL 0A000`.
- **Shared SQL scanner (`rizzdb_sql::scanner`):**
  - Exported `split_sql_statements`, `strip_leading_sql_comments`, `peek_leading_sql_keyword`,
    `strip_sql_comments`, and `scan_parenthesized_sql` (supporting `'...'`, `E'...'`, `"..."`,
    `$tag$...$tag$`, `--`, and nested `/* ... */`), replacing all 5 hand-rolled scanners across
    `rizzdb-server` and `rizzdb`, fixing `BEGIN/*c*/`, `COPY(SELECT 1)`, and `DEALLOCATE "my stmt"`,
    and adding `$tag$...$tag$` dollar-quoted string support in `rizzdb-sql`'s lexer.
- **Server hardening, blocking accept wakeup & structured stderr logs:**
  - Empty `RIZZDB_PASSWORD=""`, `--password ""`, empty `--password-file`, and empty
    `AuthConfig.password` fail closed; `cleartext` without `require_tls` warns on stderr.
  - Switched TCP/metrics listeners to blocking `accept()` with guarded loopback self-connect
    wakeup on shutdown (`ServerHandle::stop_threads`), reducing loopback connect latency from
    ~10 ms to ~0.5 ms median; added structured stderr event logs for startup recovery, auth/TLS
    failures, connection saturation, statement timeouts, and broken disconnects.
- **Verification:** Live `SRV-protocol-probes.py` (0.5 ms median connect latency),
  `SRV-auth-probes.py` fail-closed verification, `SRV-cancel-backpressure-desync.py` (10/10
  `framing=OK`), new `pgwire_extended.rs` & `scanner.rs` tests, independent review (all 6
  findings resolved), and full `check-closeout.py --pre-push` green.

