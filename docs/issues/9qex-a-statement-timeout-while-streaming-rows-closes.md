---
id: ISS-9qex
title: "A statement timeout while streaming rows closes the connection instead of sending 57014"
status: planned
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-17
---

# ISS-9qex — A statement timeout while streaming rows closes the connection instead of sending 57014

## Goal

When a simple-protocol or unbounded `Execute` of a `SELECT` hits `statement_timeout` while its
rows are being written, the server drops the connection: the client sees "server closed the
connection unexpectedly" instead of an `ErrorResponse` with SQLSTATE `57014`. PostgreSQL ends
the statement with the error and keeps the session.

Reproduce with `rizzdb-server --statement-timeout-secs 2`, a 20,000-row table `h`, and psycopg:
`SELECT * FROM h a, h b` closes the connection after 2 s; `SELECT count(*) FROM h a, h b`
returns `57014` and keeps it.

Cause: `ClientStream::write_all_checked` / `flush_inner_checked` (`crates/rizzdb-server/src/wire.rs`)
check the statement deadline between socket writes and fail with an I/O error, which can leave a
frame half written, so the session must close. While the client keeps reading, most of a large
result's time is spent writing, so the deadline almost always fires there.

`pgwire_extended::materialized_result_holds_pool_during_slow_read_and_statement_timeout_aborts_wire_write`
asserts the close for a client that has stopped reading; the fix has to tell that case (the
write blocks on the socket) from a client that keeps reading while the statement runs out of
time.

Done when a statement timeout (and a `CancelRequest`) during streaming ends the statement with
`57014` at a frame boundary and the connection stays usable, with a server suite test; a client
that stops reading is still bounded by the socket write timeout.
