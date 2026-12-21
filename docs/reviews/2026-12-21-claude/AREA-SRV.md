# SRV — network server, security and operations surface

Reviewer area: `crates/rizzdb-server`, `crates/rizzdb` facade, `crates/rizzdb-demo-shop` + `web/`,
`experimental/rizzdb-http`, `experimental/rizzdb-otel`, `.github/workflows/*`, dependency surface.
All black-box probes ran against `/home/user/rizzdb/target/release/rizzdb-server` on ports
55500–55599. Reproducers and evidence: `/home/user/rizzdb/docs/reviews/2026-12-21-claude/SRV-*`.
Every script is self-contained (`<script> <server-binary> <workdir> [--port N]`, starts and kills its
own server). No tracked file was modified; no throwaway Rust test was needed.

Severity legend as in COMMON.md. One P1 that I consider the top item, one further P1, the rest P2.

---

## SRV-1 — P1 — CancelRequest while the server is blocked sending rows corrupts the result stream (frame desync, wrong row bytes, client hang) — CONFIRMED

**Area:** pgwire result streaming (`crates/rizzdb-server/src/wire.rs`).

**Evidence (code).**
- `ClientStream::write` (`wire.rs:582-598`) flushes its 16 KiB `write_buf` with
  `write_all_checked(&pending)` and then unconditionally does `self.write_buf.clear()` before
  propagating the result (`res?`). `flush` (`wire.rs:600-609`) does the same.
- When a socket write blocks for one tick (`SO_SNDTIMEO` = 100 ms, `wire.rs:151`) the
  `WouldBlock/TimedOut` arm calls `check_write_abort` (`wire.rs:352-389`). If the session cancel
  flag is set it returns `io::Error::new(io::ErrorKind::Interrupted, "statement cancelled during
  write")` (`wire.rs:368-371`).
- Every protocol message is emitted with `std::io::Write::write_all` (`write_msg`,
  `wire.rs:923-936`; same in the row encoders). **`write_all` retries on `ErrorKind::Interrupted`
  by contract.** The retry calls `ClientStream::write` again, finds `write_buf` empty and simply
  buffers the current message. The part of the previous 16 KiB buffer that had not reached the
  socket is silently gone; a prefix of it (ending in the middle of a DataRow) was already sent.
- The row loop then sees the cancel at the next frame boundary (`check_frame_cancel_or_timeout`,
  `protocol.rs:2961`) and emits `ErrorResponse 57014` + `ReadyForQuery`, i.e. the server treats the
  session as healthy.

So the intended "stalled reader ⇒ abort the connection" path (ISS-9qex outcome) is not taken for
cancels: the error kind chosen for "cancelled" is the one kind that the standard library swallows.
The statement-timeout sibling uses `ErrorKind::TimedOut`, which is not retried, hence it closes the
connection instead (SRV-3).

**Failure scenario.** Any client that is not draining the socket for ≥ ~100 ms when its
CancelRequest is processed: an application iterating a streamed result (psycopg `cur.stream()`,
single-row mode, any driver that reads lazily) while a watchdog/timeout thread calls `cancel()`;
a slow or congested link (< ~160 KiB/s makes every 16 KiB write block longer than one tick). The
client receives a truncated `DataRow` followed by bytes from the middle of later frames, then the
`E`/`Z` bytes somewhere inside what it believes is row data.

**Reproduction.** `python3 docs/reviews/2026-12-21-claude/SRV-cancel-backpressure-desync.py
target/release/rizzdb-server <workdir> --port 55531` → `SRV-cancel-backpressure-desync.txt`:

```
control: CancelRequest while the client reads without pause (expect clean 57014 + ReadyForQuery):
    bytes=16582230 rows_ok=389286 framing=OK parsed E57014/Z=True/True ...
bug: client pauses 0.8s, CancelRequest arrives 0.3s into the pause (5 trials):
  0: ... framing=BROKEN parsed E57014/Z=False/False raw-57014-bytes-present=True server-answers-next-query=True
      offset 22543154: malformed DataRow (len 44): b'\x00\x04\x00\x00\x00\x03175\x00\x00\x00\x07row\x00\x04\x00\x00\x00\x03175...'
  3: ... offset 22182281: frame b'D' len 1024 runs past end of stream
  4: ... offset 27045728: well-framed DataRow with WRONG CONTENT [b'209', b'row 209', b'1698', b'ro\x00\x04\x00\x00\x00\x03']
libpq/psycopg, cur.stream() + conn.cancel() from a timer thread while the app is busy:
  0: CLIENT HUNG: still blocked inside libpq after 25s (server idle, waiting for the next query)
  1: ... DatabaseError: message contents do not agree with length in message type "D" | lost synchronization with server ...
  2: ... DatabaseError: insufficient data in "D" message | lost synchronization with server: got message type "w", length 540488248 ...
```

5/5 raw trials broke framing in each of three runs (15/15). In 4 of those 15 the first bad frame was
a *well-framed* DataRow whose field bytes are wrong (the frame length happens to fit), i.e. a row a
driver in row-by-row mode would hand to the application before failing on the next frame; in the
libpq runs I did not observe a wrong row delivered (`wrong_rows_delivered=0`), only "lost
synchronization" errors, and in 1 of 4 libpq trials in each complete run the client **hung** (libpq waiting for
the remainder of a bogus huge message while the server sits idle in ReadyForQuery; it would last
until the 1 h connection timeout).

**Not covered by existing tests / docs.** `pgwire_extended.rs:2887`
`streaming_statement_timeout_and_cancel_return_57014_and_keep_connection_usable` only cancels an
actively reading client. `docs/postgresql-compatibility.md` DIFF-41 states "None (closed)". The
same `Write` impl serves `COPY ... TO STDOUT` and the TLS transport, so both are very likely
affected (PLAUSIBLE, not run).

**Fix direction (for the lead, not applied).** Do not signal cancel with `ErrorKind::Interrupted`;
never drop `write_buf` on a failed flush without marking the stream dead; on a write-blocked cancel
either keep waiting for the frame boundary or close the connection.

---

## SRV-2 — P1 — Bytes that are not valid UTF-8 are silently replaced by U+FFFD and stored; `client_encoding` in the startup packet is ignored — CONFIRMED

**Area:** pgwire input decoding.

**Evidence.** `protocol.rs:1178-1179` (Simple Query text), `wire.rs:792` (`read_cstr`: Parse SQL,
names), `wire.rs:661/666` (startup parameters) use `String::from_utf8_lossy`. The startup parameter
`client_encoding=LATIN1` is accepted and the server answers `ParameterStatus client_encoding=UTF8`
with no error or notice (an explicit `SET client_encoding = 'LATIN1'` is rejected with `0A000`, so
the server knows it cannot transcode). Not listed in `docs/postgresql-compatibility.md`
(no `client_encoding`/`22021` entry). Bound *parameters* are validated (`22P02`), literals are not.

**Failure scenario.** A client whose encoding is not UTF-8 (psql on a Windows code page,
`PGCLIENTENCODING=LATIN1`, a legacy app, a `\i` of a Latin-1 dump) inserts `'café'`; the statement
succeeds and the table permanently holds `caf\uFFFD`. PostgreSQL either transcodes or fails with
`22021 invalid byte sequence`. The damage is silent and irreversible.

**Reproduction.**
`PGCLIENTENCODING=LATIN1 psql "host=127.0.0.1 port=55533 dbname=db user=u" -c "insert into e values (2, 'caf$(printf '\xe9')')" -c "select id, s, octet_length(s) from e"`
→ `INSERT 0 1`, row `2 | caf� | 6` (3 ASCII bytes + EF BF BD). Also item 1 of
`SRV-protocol-probes.py` / `.txt`: `insert ... 'bad\xff\xfeutf'` → `INSERT 0 1`, stored
`b'bad\xef\xbf\xbd\xef\xbf\xbdutf'`. Item 2 there: a NUL byte inside a bound text parameter is
stored (`b'a\x00b'`, length 3; PostgreSQL rejects with 22021) — minor, listed for completeness.

Severity note: P1 because it is silent alteration of user data on the write path; it only triggers
for non-UTF-8 input.

---

## SRV-3 — P2 — Statement timeout during streaming still closes the connection without any error when the reader pauses ≥ 100 ms; DIFF-41 says "None (closed)" — CONFIRMED (partly by design)

**Evidence.** Same blocked-write branch as SRV-1: `check_write_abort` returns `TimedOut` once
`statement_deadline` has passed (`wire.rs:373-380`), the I/O error ends the session. ISS-9qex
(closed 2026-12-20) accepts this for "a client that stops reading", but the threshold is a single
100 ms send tick, not the socket write timeout, and the compatibility table claims parity.
`SRV-stream-timeout-drop.py` / `.txt` (`--statement-timeout-secs 2`):

```
A reader never pauses              :  2.02s ... end=ErrorResponse 57014 ... + ReadyForQuery  session usable after: yes
B reader pauses 0.5s before t=2s    :  2.32s ... end=EOF  session usable after: NO (connection closed by server)
```

**Scenario.** Any export that outlives the timeout while the consumer applies back-pressure
(slow link, client-side processing) ends as "server closed the connection unexpectedly" instead of
`57014`. Aggravating: the default is 30 s, `SET statement_timeout` is rejected (`0A000`, see
SRV-8) so a session cannot raise it, and the server logs nothing, so the operator has no trace.

---

## SRV-4 — P2 — Authentication fails open on empty secrets — CONFIRMED

**Evidence.** `bin/rizzdb-server.rs:338` drops an empty `RIZZDB_PASSWORD`
(`.filter(|s| !s.is_empty())`) and starts with no authentication at all; `read_password_file`
(`:35`) returns `""` for an empty file and that empty string becomes the password. Binding a
non-loopback address without auth only prints a warning (`lib.rs:498`; that part is an explicit
ADR-0055 decision).

**Scenario.** A deployment template whose secret is unset (`RIZZDB_PASSWORD=""` from an empty
Kubernetes/Compose variable) with `--listen 0.0.0.0:5432` comes up as an open superuser database;
the only signal is one stderr line. An empty secret file yields a server that any raw SCRAM client
enters with the empty password.

**Reproduction.** `SRV-auth-probes.py` cases A and B (`SRV-auth-probes.txt`):
`raw SCRAM login with empty password: ok=True`; `RIZZDB_PASSWORD='' and --listen 0.0.0.0` →
`login without credentials: ok=True (AuthenticationOk without any challenge)`.

---

## SRV-5 — P2 — 32 idle TCP connections lock out every new login — CONFIRMED (known design limit)

**Evidence.** `DEFAULT_MAX_PRE_AUTH_CONNECTIONS = 32`, `DEFAULT_AUTH_TIMEOUT = 10 s`
(`lib.rs:39-41`), no per-peer limit. `SRV-preauth-lockout.py` holds 32 silent sockets and reopens
them every 10 s: every legitimate login during 16 s got `FATAL 53300 too many connections`;
recovery is immediate after release. Authenticated sessions are unaffected (that is what ADR-0055's
amendment bought). PostgreSQL has the same class of weakness with larger numbers; reported because
32 sockets per 10 s is trivially cheap and nothing is logged.

---

## SRV-6 — P2 — Authentication hardening gaps — CONFIRMED (code + probes)

One finding, several facets; none is a bypass.
- **No log line for failed (or successful) logins**; the server prints only the "listening" line.
  184 failed SCRAM attempts in 2 s from one thread, no back-off, no lockout
  (`SRV-auth-probes.txt` C). Only `rizzdb_server_auth_failures_total` on the optional metrics port.
- **The server keeps the plaintext password** and derives a fresh salted verifier per connection
  (`scram.rs`, PBKDF2 4096 per attempt, ≈3.4 ms CPU per unauthenticated attempt). No stored
  verifier format, so the secret must be provisioned in clear (flag/env/file).
- **No channel binding** (`SCRAM-SHA-256-PLUS` not offered, gs2 `n`/`y` only) and **no SASLprep**
  (non-ASCII passwords that a client normalises will not match).
- **`--auth-method cleartext` is accepted over plain TCP** without `--require-tls` and without a
  warning (`SRV-auth-probes.txt` E).
- **No roles or privileges**: one credential, `is_superuser = on` for everyone; `--user` omitted
  means any user name is accepted. Maintenance statements are gated by a server flag only.
  (Roles/hosted ops are MS-0024 scope — say so in the report rather than as a defect.)
What is right: CSPRNG nonce (18 bytes) and salt (16 bytes) fresh per attempt, constant-time proof
and user comparison, identical error for unknown user and wrong password, replayed client-final and
tampered `c=` rejected, random 32-bit cancel key compared in constant time.

---

## SRV-7 — P2 — Extended-protocol divergences that can confuse a pipelining client — CONFIRMED

`SRV-protocol-probes.py` / `.txt` items 5 and 6; code `protocol.rs:1318-1329` (unknown tag →
`write_error` + `write_ready`, no `skip_until_sync`).
- An unsupported message inside a pipeline (`P B E`, `F`, `P B E`, `S`) yields
  `1 2 C(INSERT 0 1) E[0A000] Z(I) 1 2 C(INSERT 0 1) Z(I)`: a **spurious ReadyForQuery**, the first
  INSERT is rolled back, and the statements *after* the error execute and commit (table ends up
  with only row 11). PostgreSQL discards everything up to Sync and sends one ReadyForQuery.
- `CopyData`/`CopyDone`/`CopyFail` outside COPY each produce `ErrorResponse 0A000` **plus a
  ReadyForQuery**; PostgreSQL ignores them silently (a client that keeps sending CopyData after the
  server already failed the COPY relies on that). The in-COPY failure path drains for at most
  `min(5 s, statement deadline)` and then closes the connection (`copy.rs`), so a long failing load
  ends in a dropped connection — PLAUSIBLE, not timed.
Reach is limited to clients that send unsupported messages or over-pipeline COPY data.

---

## SRV-8 — P2 — Simple-query splitting and session settings gaps — CONFIRMED

`SRV-protocol-probes.txt` items 3, 4, 7, 8.
- `split_statements` (`protocol.rs:3991`) does not understand backslash escapes in `E'...'`
  although the lexer does: `insert into t values (3, E'it\'s; ok')` → `42601 unterminated escape
  string literal` (same text without `;` works). Any `E''` literal containing `\'` followed later
  by `;` cannot be sent over Simple Query.
- Dollar-quoted strings are not supported (`42601 expected parameter index after '$'`); I found no
  entry for it in the compatibility table.
- `SET statement_timeout` → `0A000`; startup `options=-c default_transaction_read_only=on` is
  silently ignored (a following `CREATE TABLE` succeeds). The isolation/read-only part is tracked
  (ISS-dgmp, MS-0024); the missing per-session timeout matters because of SRV-3.
- Parameter index limit is 32767 (`$32768` → 42601; PostgreSQL allows 65535) — affects bulk
  `INSERT ... VALUES` generated by ORMs.

---

## SRV-9 — P2 — Every new connection pays ~10 ms — CONFIRMED

The accept loop is non-blocking with `thread::sleep(10 ms)` on `WouldBlock` (`lib.rs:828`).
40 connects: min 9.2 ms, median 10.1 ms, max 10.6 ms (`SRV-protocol-probes.txt` item 9), on
loopback. Caps un-pooled workloads at ~100 connects/s per client and skews "connection per request"
benchmarks.

---

## SRV-10 — P2 — Operations gaps (mostly already tracked) — CONFIRMED

- **No signal handling**: SIGTERM kills the process in 1 ms mid-flight; clients see "server closed
  the connection unexpectedly". Durability held: 8341 acknowledged commits from 6 writers, all
  present after restart, `VERIFY OK` (`SRV-sigterm-and-idle.txt`). **Already tracked** (ISS-g798,
  `planned`, P1, MS-0024) — do not double-report.
- **No logging at all** beyond the listening line: no connection, auth-failure, statement-timeout,
  disconnect or slow-query record (seen in every server log captured by the probes). Not found as a
  tracked issue.
- **TLS certificate is loaded once**; no reload path (code reading; rotation needs a restart that,
  per the previous point, is abrupt).
- **No dependency advisory gate**: no `cargo deny`/`cargo audit`/Dependabot config in the repo or
  workflows (144 packages in the committed `Cargo.lock`; rustls 0.23.47 / ring 0.17.14 /
  rustls-webpki 0.103.17 are current lines). `fuzz-weekly.yml:61` uses `actions/cache@v4` by tag —
  the only action in the repo not pinned to a commit SHA.
- **Demo image** base layers are referenced by mutable tag (`node:26-slim`, `rust:slim-trixie`,
  `debian:trixie-slim` via `mirror.gcr.io`), not by digest, so the image is not reproducible.

---

## SRV-11 — P2 — Public demo: unauthenticated write and telemetry-ingest endpoints have no rate or total-size limit — PLAUSIBLE (code reading; live site deliberately not touched)

`crates/rizzdb-demo-shop/src/http.rs`: reviews, cart, checkout, order cancel (caller-chosen
`user_id`), `/api/events/track` and OTLP `POST /v1/*` (≤128 KiB per request, `http.rs:18`) are
unauthenticated; OTLP retention is time-based only (24 h). Cloud Run gives the instance 512 MiB
with an in-memory filesystem, so a loop of ingest requests should grow the data directory until the
instance is OOM-killed and the demo resets. Admin *read* APIs (customers, orders, dashboard,
`/api/memory`) are public by design (synthetic data); admin *writes* fail closed without
`RIZZDB_ADMIN_TOKEN` (constant-time compare); the deploy workflow passes no token, so as deployed
by that workflow they are disabled. Also: Cloud Run `--concurrency=80` (`deploy-demo.yml:264`) exceeds the
HTTP server's 64-connection cap (`rizzdb-http/src/lib.rs:55`), so a burst gets 503s from the app
rather than queueing. What would confirm: a local `docker run` with a 512 MiB limit and an ingest
loop.

---

## What looked solid

- **Data-dir locking:** a second server on the same `--data` exits with `database locked ... held
  by another process`; no corruption path.
- **Wire fuzzing** (`SRV-wire-fuzz.py`, ~60 deterministic malformed-message cases before/after auth
  plus 4000 seeded mutations): no crash, no panic line, RSS 15.8 → 18.6 MiB, thread count back to
  baseline, `VERIFY OK`, session state intact after each recoverable case
  (`SRV-wire-fuzz.json`). Length fields (0, negative, 2^31-1, > cap), truncated Parse/Bind/Execute,
  negative counts, 400 statements / 200 portals (caps enforced), 4097-statement query, slowloris
  startup (closed at 10 s) all bounded.
- **Resource bounds:** nesting depth 64 / operator chain 256 / token and node caps hold up to
  200k-deep inputs; statement timeout interrupts joins, sorts, DISTINCT, recursive CTEs,
  aggregates at ~2.0 s; query memory budget returns 53200; client disconnect stops the query;
  idle-in-transaction timeout fires (25P03); `catch_unwind` per connection and per message, no
  `panic = "abort"`.
- **Cancel:** wrong key ignored, right key cancels in ~10 ms and the session stays usable when the
  client is reading (the back-pressure case is SRV-1). ADR-0055 also says plaintext CancelRequest is
  ignored under `--require-tls`; I read that in code but did not probe it.
- **TLS:** rustls 0.23 safe defaults, TLS 1.0/1.1 refused, `--require-tls` rejects plaintext
  startup with 28000, plaintext pipelined behind SSLRequest is discarded rather than interpreted.
- **File system reach from SQL:** COPY is STDIN/STDOUT only; BACKUP is confined to
  `--backup-root` (`..` rejected, canonicalised, re-checked after create); VERIFY/CHECKPOINT/
  COMPACT need `--allow-maintenance`. No path to arbitrary server files found.
- **Extended-protocol state machine** for supported messages: error → skip to Sync, implicit
  pipeline transaction rollback, portal suspension and destruction at Sync, Describe S vs P,
  25P02 in failed transactions, empty query, multi-statement rollback, duplicate statement names.
- **HTTP server (`rizzdb-http`):** bounded request line/headers/body, `Transfer-Encoding` → 501,
  conflicting `Content-Length` → 400, slot guard released on panic; `/metrics` listener bounded
  (2 KiB request, 2 s deadline, 16 concurrent), 75 series, one low-cardinality label.
- **Demo SQL:** every request-derived string goes through `sql_escape` (`shop.rs:2195`) or is a
  parsed integer / whitelisted keyword; plain `'...'` literals treat backslash literally, so the
  escaping is sound. `/api/sql` guard holds against data-modifying CTEs, `EXPLAIN ANALYZE <DML>`,
  `SELECT INTO`. No `dangerouslySetInnerHTML`/`innerHTML` in `web/src`; no admin token in the
  bundle or `localStorage`.
- **CI/CD:** no `pull_request`/`pull_request_target` triggers at all, `permissions: contents: read`
  everywhere except the two WIF workflows, third-party actions pinned by SHA, deploy via Workload
  Identity Federation bound to this workflow on `main`, non-root runtime user, `Cargo.lock`
  committed, `unsafe_code = "deny"`.

## Covered / not covered

Covered: everything listed above, by code reading of `rizzdb-server` (`protocol.rs`, `wire.rs`,
`scram.rs`, `lib.rs`, CLI, `copy.rs` outline), `rizzdb-http`, demo `http.rs`/`shop.rs`/admin SQL
builders, deploy workflow and Dockerfile, plus the probes.

Not covered: disk-full behaviour; TLS and `COPY TO STDOUT` variants of SRV-1 (same code path, not
run); `experimental/rizzdb-otel` store internals beyond bounds/retention; the `rizzdb` embedded
facade API in depth; `cargo audit` against the advisory database (needs a non-registry network
fetch); memory growth with 128 authenticated connections each sending 16 MiB messages; the live
demo (by rule); long-duration soak.
