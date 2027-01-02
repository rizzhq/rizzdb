# Server Runtime, Wire Protocol & Security

## At a Glance

`rizzdb-server` is a **synchronous, zero-`tokio`, zero-`unsafe` PostgreSQL v3.0 server** built on
`rustix::event::poll`, Unix self-pipes, and `signal-hook`. One `rizzdb-reactor` thread accepts
connections, isolates pre-auth handshakes (`Startup`, TLS, `SCRAM-SHA-256-PLUS`) without holding
engine locks, services cleartext `CancelRequest` packets on a dedicated fast lane, and hands
authenticated sockets to per-session workers backed by the same `SqlSession` used by the embedded
Rust facade.

On shutdown, `SIGTERM` drives a **two-phase drain** (`/readyz` flips to `503`, idle sessions close
immediately, active transactions get up to 30 s to finish) before forced cancellation and clean
`Database::close()`.

```mermaid
flowchart LR
    tcp["TCP Listener\n(pgwire v3.0)"] --> reactor["rizzdb-reactor\n(rustix::event::poll)"]
    reactor -- "cleartext CancelRequest\n(FAST_LANE_CAP = 64)" --> cancel["Constant-time\nCancel Dispatch"]
    reactor -- "pre-auth pool\n(max 32, 10 s timeout,\n0 engine locks)" --> auth["TLS + SCRAM-SHA-256-PLUS\n(ReadWrite / ReadOnly)"]
    auth -- "max 128 sessions" --> sess["Session Worker\n(SqlSession + StreamingPortal)"]
    http["HTTP Ops Listener\n/healthz /readyz /metrics"] --> reactor
    sig["SIGTERM / SIGINT"] --> drain["Two-Phase Shutdown\nRunning -> Draining -> ShuttingDown"]
```

### Core Invariants

1. **Pre-auth isolation:** Pre-auth handlers (`Startup`, `SSLRequest`, `CancelRequest`, `SCRAM`)
   hold zero shared or engine locks across I/O/timeouts and enforce bounded packet size (`64 KiB`),
   concurrency (`32`), and O(1) pre-derived credential verification.
2. **Poison-on-partial-write & strict UTF-8:** Any wire write/flush error latches
   `ClientStream.broken = true` and terminates the connection cleanly (never emitting
   `ErrorResponse` onto a half-flushed frame); invalid UTF-8 and `\0` fail with `22021`.
3. **Engine-enforced read-only perimeter:** `PrincipalMode::ReadOnly` sets an immutable
   `principal_read_only` latch on `SessionGucs` with no raw escape hatch (`BEGIN READ WRITE` /
   `RESET` fail closed).
4. **Zero SQL-to-host-FS escape:** SQL can never touch arbitrary host paths; `BACKUP TO` requires
   `--allow-maintenance` + `--backup-root` and confines targets via `O_DIRECTORY | O_NOFOLLOW`
   descriptor walks.
5. **Version-gated caches & HashDoS defense:** Caches validate `(engine_id, BindEnvKey)` at one
   entry gate; untrusted query hash tables use per-statement keyed `FoldHasher` derived from OS
   CSPRNG.

### Code Map

| Path | Responsibility | Key Entry Points |
| --- | --- | --- |
| [`crates/rizzdb-server/src/reactor.rs`](../../crates/rizzdb-server/src/reactor.rs) | Single poll reactor, resilient accept loops, fast-lane cancel, `SIGTERM` drain | `ShutdownPhase`, `FAST_LANE_CAP` |
| [`crates/rizzdb-server/src/wire/`](../../crates/rizzdb-server/src/wire/) | Atomic `pgwire` framing, `ClientStream` poison-on-partial-write, `TrackedTlsConn` | `write_msg`, `ClientStream::is_broken` |
| [`crates/rizzdb-server/src/protocol/`](../../crates/rizzdb-server/src/protocol/) | Connection state machine, Simple/Extended Query, resumable `StreamingPortal`, `COPY` | [`portal_stream.rs`](../../crates/rizzdb-server/src/protocol/portal_stream.rs), [`control.rs`](../../crates/rizzdb-server/src/protocol/control.rs), [`copy/copy_to.rs`](../../crates/rizzdb-server/src/copy/copy_to.rs) |
| [`crates/rizzdb-server/src/scram.rs`](../../crates/rizzdb-server/src/scram.rs) | Pre-derived `ScramVerifier`, `SCRAM-SHA-256-PLUS` channel binding, anti-enumeration | `RuntimeAuth`, `PrincipalMode`, `constant_time_eq` |
| [`crates/rizzdb-server/src/system.rs`](../../crates/rizzdb-server/src/system.rs), [`pressure.rs`](../../crates/rizzdb-server/src/pressure.rs) | Cgroup auto-sizing, 3-tier memory-pressure watchdog, `/metrics` | `ResourceLimits`, `MemoryPressureController` |
| [`crates/rizzdb/src/lib.rs`](../../crates/rizzdb/src/lib.rs) | Embedded Rust facade with `SessionGucs` & `cancel_handle()` parity | `Connection`, `Database` |

*Related specs:* [architecture.md](architecture.md) · [memory-and-io.md](memory-and-io.md) ·
[sql-and-types.md](sql-and-types.md) · [query-execution.md](query-execution.md) ·
[crates-and-errors.md](crates-and-errors.md)

---

## 1. Event-Driven Server Runtime & Two-Phase Shutdown

`rizzdb-server` runs a synchronous, zero-`tokio`, zero-`unsafe` runtime
([ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md),
[ADR-0110](../adr/0110-event-driven-server-runtime-pre-auth.md)) built on `rustix::event::poll`,
Unix self-pipes (`UnixStream::pair()`), and `signal-hook` (`low_level::pipe::register`) for
`SIGTERM`/`SIGINT`:

- **Single reactor ([`reactor.rs`](../../crates/rizzdb-server/src/reactor.rs)):** Polls the shutdown
  wake pipe, `pgwire` TCP listener, optional HTTP ops listener, and non-blocking pre-auth sockets.
  Both accept loops retry transient errors (`EMFILE`, `ENFILE`, `ECONNABORTED`, `ECONNRESET`,
  `Interrupted`) with bounded exponential backoff (`5 ms` -> `100 ms`), throttled stderr
  diagnostics, and `rizzdb_server_accept_errors_total`.
- **Pre-auth `CancelRequest` fast-path:** Cleartext `CancelRequest` packets (when `!require_tls`)
  are serviced inline in `rizzdb-reactor` before `max_connections` / `max_pre_auth_connections`
  gating using `FAST_LANE_CAP = 64` / `FAST_LANE_TIMEOUT = 2 s` so pre-auth saturation cannot starve
  cancellation. Non-zero 32-bit `BackendKeyData` cancel secrets come from OS CSPRNG
  (`scram::random_cancel_key`) and verify in constant time.
- **Zero-tick idle wait & safe disconnect probing:** Authenticated sessions wait via
  `poll([tcp_fd, wake_rx], exact_deadline)` (no periodic `SO_RCVTIMEO` ticks) and probe disconnects
  with `rustix::net::recv(..., MSG_PEEK | MSG_DONTWAIT)` without toggling `O_NONBLOCK`.
- **Two-phase `SIGTERM` drain (`ShutdownPhase`;
  [ADR-0133](../adr/0133-two-phase-sigterm-drain-and-readiness-probe.md)):**
  1. First `SIGTERM` (or `ServerHandle::shutdown()`) enters `Draining`: `/readyz` returns
     `503 Service Unavailable`, new logins fail with `57P01`, idle sessions close immediately, and
     active queries/txns get up to `shutdown_drain_timeout` (`--shutdown-drain-secs`, default
     `30 s`).
  2. When the drain window expires — or immediately on a second `SIGTERM` or any `SIGINT` (which
     bypasses `Draining` via `ServerHandle::shutdown_fast()`) — the server enters `ShuttingDown`,
     cancelling remaining sessions and cooperative maintenance (`BACKUP`, `VERIFY`, `CHECKPOINT`,
     `COMPACT`) and calling `Database::close()`.
- **HTTP ops endpoints (`--metrics-listen`):** `GET`/`HEAD` `/healthz` (`200 OK`), `GET`/`HEAD`
  `/readyz` (`200 OK` only in `Running`, else `503`), `GET` `/metrics` (Prometheus text), and `GET`
  `/metrics.json` (directory/FD walks cached with `SLOW_STATS_TTL = 5 s`).
- **Connection panic teardown:** [`protocol/`](../../crates/rizzdb-server/src/protocol/) (`mod`,
  `conn`, `session`, `auth`, `control`, `simple`, `extended`, `prepared`, `portal_stream`) catches
  panics at the connection boundary, drops `SessionState` immediately (releasing `OwnedTxn` and its
  snapshot pin), emits `FATAL XX000` only if `!stream.is_broken()`, and closes the socket.

---

## 2. Wire Framing, Strict UTF-8 & Protocol Semantics

- **Atomic framing & poison-on-partial-write ([`wire/`](../../crates/rizzdb-server/src/wire/)):**
  `write_msg` emits `[tag, len, payload]` atomically without an unmetered full-frame heap copy for
  payloads `> 512` B. `ClientStream::check_write_abort` maps `CancelRequest` to `ConnectionAborted`
  and statement timeout to `TimedOut` (latching `ClientStream::statement_timed_out()`, never
  returning `ErrorKind::Interrupted`). Any error in `write_all_checked` / `flush_inner_checked`
  (including TLS flush retries) latches `ClientStream.broken = true` (`is_broken()`), causing
  subsequent writes to fail with `BrokenPipe` and closing the connection cleanly without emitting
  `ErrorResponse` or `ReadyForQuery` onto a half-flushed frame. Binary parameters (including
  `INTERVAL` OID `1186` with non-zero months) delegate uniformly to
  `DataType::decode_pg_binary_oid_with_enums`.
- **Strict UTF-8 & NUL rejection (`Error::InvalidEncoding`, `22021`):** All wire cstrings, startup
  packets, Simple Query payloads, text/binary-text parameters, and GUC names/values reject invalid
  UTF-8 and `\0`; non-UTF8 startup `client_encoding` fails at connect; backend cstring emitters
  sanitize `\0`.
- **Extended Query, `COPY` & single SQL scanner:**
  - `handle_parse` runs `split_single_extended_statement` before dispatch, rejecting multi-statement
    `Parse` frames with `42601`.
  - Stray `CopyData`/`CopyDone`/`CopyFail` outside `COPY` are ignored; unknown frontend tags set
    `skip_until_sync = true` without premature `ReadyForQuery`. `StatementKind::Sql::cached_desc`
    keys on `BindEnvKey { catalog_version, time_zone, search_path }`; both `Describe('S')` and
    `Describe('P')` record `StoredStatement.result_shape` and meter `result_shape` /
    `StoredPortal.described` in `SessionMemoryPool`.
  - `COPY FROM STDIN` desync uses typed `CopyError::{Engine(Error), Desync(Box<Error>)}`
    ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)); `COPY TO STDOUT`
    ([`copy/copy_to.rs`](../../crates/rizzdb-server/src/copy/copy_to.rs)) stages output in metered
    `TrackedBuf`s; `COPY ... WITH (NULL ...)` rejects `\r`, `\n`, `DELIMITER`, and CSV `QUOTE`
    (`22023`).
  - `rizzdb_sql::scanner` (`split_sql_statements`, `strip_leading_sql_comments`,
    `peek_leading_sql_keyword`, `strip_sql_comments`, `scan_parenthesized_sql`) is the sole SQL
    scanner shared across `rizzdb-sql`, `rizzdb-query`, and `rizzdb-server`
    ([ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md),
    [ADR-0135](../adr/0135-pgwire-default-and-multi-protocol-server.md)).

---

## 3. Pull-Based Resumable Portals & Embedded Facade Parity

- **`StreamingPortal` (`PORTAL_ONE_SELECT`,
  [`protocol/portal_stream.rs`](../../crates/rizzdb-server/src/protocol/portal_stream.rs)):** On
  `Execute(max_rows > 0)` for a read-only `SELECT` over a clean snapshot
  (`!tx.has_writes() && !tx.has_staged_ddl()`), `handle_execute` opens an owned `'static` read-only
  `OwnedTxn` (`Session::read_at(tx.snapshot_ts())` inside a txn, else `Session::begin_read_only()`)
  and drives `PreparedSql::stream_query` behind a demand-driven `Mutex + Condvar` batch channel
  (zero `unsafe`). Each `Execute(max_rows)` slices exact `max_rows` rows from the single in-flight
  `ResultBatch` and emits `PortalSuspended` without peeking ahead
  ([ADR-0078](../adr/0078-physical-execution-is-push-pipelines-of-sources.md),
  [ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)).
- **Caps, fallback & teardown:** Streaming portals cap at `MAX_STREAMING_PORTALS_PER_CONN = 4`
  (`max_connections * 2` server-wide). Dirty txns, DML `RETURNING`, locking `SELECT`, utility
  commands, and overflow portals use metered `FillPortalStore` (`PortalResult::Rows`).
  Closing/dropping a portal or ending/aborting a txn cancels the channel and joins the producer
  synchronously, releasing `SnapshotPin` and `MemoryReservation` immediately. `handle_bind` meters
  decoded parameters against `QueryMemoryPool` + `SessionMemoryPool`; `handle_parse` and
  `handle_describe` enforce `statement_timeout` (`57014`).
- **Embedded facade parity ([`crates/rizzdb/src/lib.rs`](../../crates/rizzdb/src/lib.rs)):**
  `Connection` wires `SessionGucs` (`search_path`, `SET`/`SET LOCAL`/`RESET`/`SHOW`/`DISCARD`) and
  `cancel_handle() -> Arc<AtomicBool>` into every `Statement` and `run_prepared_sql`.
  `Database::{bulk_load_with_mode, insert_rows_with_durability, fts_search}` honor `QueryMemoryPool`
  and `statement_timeout`.

---

## 4. Authentication, TLS & Read-Only Principal Perimeter

- **Fail-closed startup & methods (`AuthConfig`, `AuthMethod`):** `AuthMethod::ScramSha256` is
  default (`--auth-method scram|cleartext`); empty passwords (`RIZZDB_PASSWORD=""`, `--password ""`,
  empty `--password-file`, empty `AuthConfig.password`) fail closed at startup. Non-loopback without
  auth or `cleartext` without `require_tls` logs a loud stderr warning.
- **Multi-principal read-only perimeter (`PrincipalMode`):** `ServerConfig::readonly_auth`
  (`--readonly-user`) adds a secondary read-only principal (requiring primary `--user`, distinct
  non-empty usernames/passwords, matching `AuthMethod`). `PrincipalMode::ReadOnly` sets an immutable
  `principal_read_only` latch on `SessionGucs` (`transaction_read_only = on`,
  `default_transaction_read_only = on`, `allow_maintenance = false`). All GUC mutations route
  through `SqlSession::{set_guc, reset_guc, reset_all_gucs}` backed by declarative `GucMeta`
  (`TransactionReadOnly` has `no_reset: true, no_reset_all: true`, so `RESET` / `SET ... DEFAULT`
  fail `0A000` and `RESET ALL` / `DISCARD ALL` skip it). Attempts to enable writes
  (`BEGIN READ WRITE` / `SET TRANSACTION READ WRITE`) fail `42501` (or `25001` with an active
  snapshot); sequence writes (`nextval`/`setval`) and maintenance (`CHECKPOINT`, `COMPACT`,
  `BACKUP`, `VERIFY`) under `effective_transaction_read_only()` fail `25006`.

<details>
<summary>Pre-derived ScramVerifier, anti-enumeration & SCRAM-SHA-256-PLUS channel binding</summary>

- **Zero-plaintext verification ([`scram.rs`](../../crates/rizzdb-server/src/scram.rs)):**
  `Server::start` builds `RuntimeAuth` once, deriving
  `(16 B salt, SCRAM_ITERATIONS = 4096 PBKDF2-HMAC-SHA-256, StoredKey, ServerKey)`, a 32 B
  per-instance `mock_nonce`, and fixed 32 B SHA-256 digests of usernames/`Cleartext` passwords,
  dropping plaintext passwords immediately. Login runs O(1) HMAC/SHA-256
  (`ClientKey = ClientProof XOR HMAC(StoredKey, AuthMessage)`, `SHA256(ClientKey) == StoredKey` via
  `constant_time_eq` with `core::hint::black_box`). RFC 5802 §5.1 parsing rejects non-empty GS2
  `authzid`, mandatory `m=` extensions, and duplicate `r=`/`c=` attributes, using `checked_add` on
  framing and `Bind` offsets.
- **Anti-enumeration:** `RuntimeAuth` evaluates all principals without short-circuiting. Unknown
  usernames get a deterministic `mock_salt = SHA256(username || mock_nonce)[..16]` with
  `doomed = true` and complete the full SCRAM round-trip before failing with `28P01`.
- **TLS & `SCRAM-SHA-256-PLUS`:** Under default `feature = "tls"` (`rustls` + `ring`),
  `TlsConfig::build_rustls` caches the RFC 5929 `tls-server-end-point` leaf cert hash
  (`scram::tls_server_end_point_hash`; X.509 DER parsing stays compiled without `tls` for fuzzing).
  Over TLS, `AuthenticationSASL` advertises `["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"]`: `-PLUS`
  checks `p=tls-server-end-point` and `c = base64(gs2_header || cert_hash)`; plain `SCRAM-SHA-256`
  over TLS accepts `n` and rejects `y` (RFC 5802 §6 downgrade protection). Per-connection TLS state
  is metered via `TrackedTlsConn` (`TLS_CONN_ESTIMATED_BYTES = 7_680` in `MemoryClass::Query`;
  [ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).

</details>

---

## 5. Safe Default Limits, Cgroup Auto-Sizing & Memory Pressure

| Parameter / Constant | Default | Scope & Enforcement |
| --- | --- | --- |
| `DEFAULT_MAX_CONNECTIONS` | `128` | Concurrent authenticated sessions (`ServerConfig::max_connections`) |
| `DEFAULT_MAX_PRE_AUTH_CONNECTIONS` | `32` | Isolated pre-auth handshake slots (`--max-pre-auth-connections`) |
| `FAST_LANE_CAP` / `FAST_LANE_TIMEOUT` | `64` / `2 s` | Dedicated reactor lane for cleartext `CancelRequest` |
| `DEFAULT_AUTH_TIMEOUT` | `10 s` | Startup + TLS upgrade + auth deadline |
| `DEFAULT_CONNECTION_TIMEOUT` | `3600 s` | Idle session disconnect (`0` disables in CLI) |
| `DEFAULT_IDLE_IN_TRANSACTION_TIMEOUT` | `300 s` | Rolls back stalled transactions to release MVCC pins (`0` disables in CLI) |
| `DEFAULT_STATEMENT_TIMEOUT` | `30 s` | Combined via `min` with `DatabaseConfig::statement_timeout`; covers `Parse`/`Describe`/`Execute` (`0` disables in CLI) |
| `DEFAULT_SHUTDOWN_DRAIN_TIMEOUT` | `30 s` | Two-phase `SIGTERM` drain window (`--shutdown-drain-secs`) |
| `DEFAULT_QUERY_MEMORY_LIMIT` | `32 MiB` | Shared `QueryMemoryPool` when unset (matches default 256 MiB `MemoryClass::Query` share) |
| `session_memory_limit` | Auto-scaled | Global `SessionMemoryPool`: `min(query_cap / 2, total_budget / 8)` clamped to `[64 KiB, 256 MiB]` |
| `MAX_STARTUP_MESSAGE_LEN` / `MAX_MESSAGE_LEN` | `64 KiB` / `16 MiB` | Pre-auth vs. post-auth wire packet byte caps |
| `MAX_STATEMENTS_PER_CONN` / `MAX_PREPARED_BYTES_PER_CONN` | `256` / `4 MiB` | Per-connection prepared-statement limits (`53200`) |
| `MAX_PORTALS_PER_CONN` / params / results | `64` / `16 MiB` / `16 MiB` | Per-connection portal count, decoded params, and suspended result caps |
| `MAX_STREAMING_PORTALS_PER_CONN` | `4` | Per-connection streaming portal cap (`max_connections * 2` server-wide) |

- **Cgroup auto-sizing ([`system.rs`](../../crates/rizzdb-server/src/system.rs)) & watchdog
  ([`pressure.rs`](../../crates/rizzdb-server/src/pressure.rs)):** `ResourceLimits::detect()`
  computes `effective_memory_bytes = min(host_total, cgroup_limit)` and `effective_cpus` across
  cgroup v2/v1/`/proc/meminfo` (CLI defaults: 60% RAM for `memory_budget` with floor `32 MiB` or
  `8 MiB` in `< 64 MiB` containers, 80% for `soft_memory_limit_bytes`, `1..=4` workers; explicit
  `--memory-budget-mb` without `--soft-memory-limit-*` auto-derives a `4/3 × budget` soft limit so
  the watchdog stays active). `MemoryPressureController` / `WatchdogThread` shed load or cancel
  victims with `CancelKind::MemoryPressure` (`53200`), always bypassing admission for
  `COMMIT`/`ROLLBACK`/`ROLLBACK TO`/`RELEASE`/`DEALLOCATE`/`DISCARD`/`CLOSE ALL` (full tiers in
  [memory-and-io.md](memory-and-io.md)).

---

## 6. Engine-Wide Security Invariants & Trust Boundaries

Five architectural invariants
([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md)) govern core and server
trust boundaries:

1. **Version-gated caches, never caller-driven invalidation:** Cached SQL plans, write templates,
   prepared memos, and view expansions validate `(engine_id, CatalogVersion)` (plus `search_path` /
   `ColumnId`) at a single execution entry gate.
2. **Pre-auth isolation:** Pre-auth wire handlers hold zero shared/engine locks across I/O or
   timeouts and enforce bounded packets (`64 KiB`), concurrency (`32`), auth timeouts (`10 s`), and
   O(1) verification.
3. **Single SQL quoting authority:** `rizzdb_core::sql_ident` (re-exported by `rizzdb-sql` and
   `rizzdb-query`) owns `quote_sql_ident*`, `quote_qualified_ident_if_needed`, and reserved-keyword
   tables across view deparsing, `pg_catalog`, `COPY`, `CHECK`, `SERIAL`, `QUOTE_IDENT`, and
   `FORMAT('%I', ...)` (pre-reserving `quoted_sql_ident_len` against `MemoryBudget`).
4. **Single authorization gate & zero SQL-to-host-FS escape:** No `COPY ... PROGRAM`, no
   user-controlled keylog/output paths, no unsandboxed extensions. Over `pgwire`, `CHECKPOINT`,
   `COMPACT`, `VERIFY DATABASE`, and `BACKUP TO` require `--allow-maintenance` (`42501`);
   `BACKUP TO` additionally requires `--backup-root` (`0A000`) and confines targets via
   `StdVfs::open_confined_backup_dir` (`openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` +
   `mkdirat`, `HELD_LOCKS` on `(dev, ino)`, rejecting non-empty targets via `list_other()` with
   `DatabaseExists`, zero `unsafe`; [ADR-0011](../adr/0011-deterministic-io-and-simulation.md)).
   `BACKUP TO` and `VERIFY DATABASE` share `enter_maintenance_control_query`
   ([`protocol/control.rs`](../../crates/rizzdb-server/src/protocol/control.rs)) for
   `pressure.enter_query(...)` and `EngineInner::{backup_with_cancel, verify_with_cancel}`
   (`VerifyResources::try_claim_lock_free` strictly atomic).
5. **CSPRNG, HashDoS defense & metered untrusted decoding:** `StdVfs::random_u64` and
   `SimVfs::new_ephemeral()` (`Database::in_memory_with`) read `getrandom::fill` (failing loudly),
   while `SimVfs::new(seed)` stays deterministic; production statements route through
   `Statement::enter_in_txn` / `Statement::attach_engine`.

<details>
<summary>Three-tier hybrid hashing & metered untrusted decode ratchets</summary>

- **Three-tier hashing:** (a) Cross-session `PlanCache::with_seed` uses `#![no_std]` keyed
  SipHash-1-3 (`SipMap`, 128-bit `Vfs::random_u64()` seed, skips SQL `> 64 KiB`); (b) per-query
  untrusted-data tables (`TrackedHashMap::new_query`, `HashJoin`, `GROUP BY`, `DISTINCT`, `UNION`,
  recursive CTE dedup, correlated memos, `InValueSet`, spill partitioning) and per-connection
  client-keyed maps (`SessionState::{statements, portals}`) use keyed `FoldHasher`
  (`FoldMap`/`FoldSet`, non-invertible `u128` folded multiply, non-zero odd multiplier guard, length
  mixing) derived via `sip_hash_13(engine_seed, stmt_nonce)` with cancel polling; (c) trusted
  internal ID maps (`TableId`, `ColumnId`, `RowId`, catalog metadata) use unkeyed `FxMap`.
- **Metered decoding & static ratchet:** `ArrayVal::decode_values_metered`, metered JSON SRFs
  (`json_array_elements`, `json_object_keys`, `json_each`, `TapeValue::to_text_value_metered`),
  per-256-token cancel polling in `parse_value_into_tape`, `MAX_SELECTIVITY_LITERAL_BYTES`
  (`64 KiB`), and `LOWER`/`UPPER` UTF-8 expansion pre-reservation (`s.len() + 2 * non_ascii_bytes`)
  bound untrusted decoding. `cargo xtask check-disallowed` (`unmetered_decode_calls`) bans
  unannotated production `JsonTape::parse(...)` and `.decode_values()` (requiring
  `// alloc-bounded: <reason>`), and `Resources::tracked_resources()` asserts
  `sr.is_some() || !self.metered()`. Every major trust-boundary change requires an adversarial
  security review alongside fuzzing.

</details>
