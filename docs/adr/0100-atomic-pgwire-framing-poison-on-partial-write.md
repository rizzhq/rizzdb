# ADR-0100 — Atomic pgwire framing, poison-on-partial-write, strict UTF-8, and shared SQL scanner

- **Status:** accepted
- **Created:** 2026-12-22
- **Amends:** [ADR-0055](0055-server-scram-sha-256-auth-and-safe-default.md)
- **Amended by:** [ADR-0110](0110-event-driven-server-runtime-pre-auth.md), [ADR-0111](0111-pre-derived-scram-sha-256-plus-verifiers-anti.md), [ADR-0125](0125-typed-queryerrorkind-cancelkind-and-single.md)
- **Related:** [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)

## Context

`rizzdb-server` previously exhibited four structural wire/server hazards:
1. `ClientStream::check_write_abort` reported `CancelRequest` as `io::ErrorKind::Interrupted`,
   which `std::io::Write::write_all` silently retried after `write_buf.clear()` dropped buffered
   bytes, corrupting pgwire framing and leaving the session open with a bogus `ReadyForQuery`.
   `COPY TO STDOUT` write errors (`copy_out_*`) were also not treated as connection-fatal.
2. Unknown wire tags emitted a premature `ReadyForQuery` without entering `skip_until_sync`,
   embedded raw bytes (including `\0`) in `ErrorResponse`, and prepared statement `cached_desc`
   ignored `search_path` changes.
3. Wire strings and startup packets used `String::from_utf8_lossy` and accepted embedded `\0`
   bytes in text parameters and GUCs instead of rejecting with SQLSTATE `22021`.
4. Five divergent hand-rolled SQL scanners in `rizzdb-server` and `rizzdb` disagreed on `E'...'`
   escapes, dollar quotes, nested `/* */` comments, and adjacent comments (`BEGIN/*c*/`), while
   empty password secrets silently started unauthenticated and the accept loop polled at 10 ms.

## Decision

1. **Atomic pgwire framing & poison-on-partial-write:**
   - `write_msg` writes `[tag, len, payload]` as a single frame buffer.
   - `ClientStream::check_write_abort` never returns `ErrorKind::Interrupted` (`CancelRequest`
     maps to `ConnectionAborted`, statement timeout to `TimedOut`).
   - Any failure in `write_all_checked` or `flush_inner_checked` (including TLS flush retries)
     sets `ClientStream.broken = true`; subsequent writes/flushes fail immediately with
     `BrokenPipe`, and `protocol.rs` treats both `pgwire_write`, `copy_out_*`, and
     `stream.is_broken()` as connection-fatal disconnects without emitting `ErrorResponse` or
     `ReadyForQuery` onto a half-flushed frame.
2. **Extended-query pipeline & `search_path` cache key:**
   - Stray `CopyData`/`CopyDone`/`CopyFail` outside `COPY` are silently ignored; unknown tags
     set `skip_until_sync = true` without premature `ReadyForQuery` and format tags safely without
     embedded NULs. Backend cstring emitters strip/sanitize NUL bytes.
   - `StatementKind::Sql::cached_desc` is keyed by `(CatalogVersion, search_path)`.
3. **Strict UTF-8 & NUL rejection (`22021`):**
   - `Error::InvalidEncoding` maps to SQLSTATE `22021`. All wire cstrings, startup packets,
     Simple Query payloads, text/binary-text parameters, and GUC names/values reject invalid UTF-8
     and embedded `0x00` with `22021`. Non-UTF8 startup `client_encoding` is rejected at connect.
4. **Shared SQL scanner in `rizzdb-sql`:**
   - `rizzdb_sql::scanner` provides the single source of truth for `split_sql_statements`,
     `strip_leading_sql_comments`, `peek_leading_sql_keyword`, `strip_sql_comments`, and
     `scan_parenthesized_sql` (handling `'...'`, `E'...'`, `"..."`, `$tag$...$tag$`, `--`, and
     nested `/* ... */`), re-exported by `rizzdb-query` and replacing all five hand-rolled copies.
   - `rizzdb-sql::lexer` also tokenizes `$tag$...$tag$` dollar-quoted string literals.
5. **Fail-closed auth, blocking accept wakeup, and structured stderr logs:**
   - Empty `RIZZDB_PASSWORD=""`, `--password ""`, empty `--password-file`, or empty
     `AuthConfig.password` fail closed at startup; `cleartext` without `require_tls` logs a
     warning.
   - Listeners run in blocking mode and wake immediately on shutdown via loopback self-connect,
     eliminating the 10 ms polling delay. Structured stderr event lines record startup recovery,
     auth/TLS failures, connection saturation, statement timeouts, and broken disconnects.

## Alternatives considered

- **Recovering mid-frame after backpressure cancel:** impossible once partial bytes of a frame
  have entered the kernel TCP send buffer without stalling indefinitely on an unread peer.
  Poisoning and closing cleanly is the only framing-safe option under bounded cancel latency.
- **Polling via `libc`/`mio` for accept wakeup:** adds `unsafe` or new dependencies; blocking
  `accept()` + loopback self-connect wakeup needs zero `unsafe` and zero extra dependencies.

## Consequences

- Clients never observe torn/re-synchronized frames or silent U+FFFD data corruption; prepared
  statement metadata tracks `search_path`; loopback connect latency drops from ~10 ms to <1 ms.
- Callers that previously relied on `RIZZDB_PASSWORD=""` meaning "disable auth" must unset the
  variable instead of exporting an empty string.

## Amendments

### 2026-12-23 — [ADR-0110](0110-event-driven-server-runtime-pre-auth.md)

Replaces loopback self-connect accept wakeups with a `rustix::event::poll` + Unix self-pipe reactor and splits `protocol.rs` into `protocol/*` modules.

### 2026-12-23 — [ADR-0111](0111-pre-derived-scram-sha-256-plus-verifiers-anti.md)

Eliminates the unmetered full-frame heap copy in `wire.rs::write_msg` for payloads `> 512` bytes while preserving atomic framing.

### 2026-12-29 — [ADR-0125](0125-typed-queryerrorkind-cancelkind-and-single.md)

Replaces string-smuggled `COPY` desync and stream timeout checks with typed `CopyError` and `ClientStream::statement_timed_out()`.
