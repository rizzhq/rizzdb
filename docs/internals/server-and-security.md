# Server Runtime, Wire Protocol & Security

This specification defines the standalone PostgreSQL v3.0 wire server ([`crates/rizzdb-server`](../../crates/rizzdb-server)), its
parity contract with the embedded Rust facade ([`crates/rizzdb`](../../crates/rizzdb)), and the engine-wide security
invariants and trust boundaries. For high-level crate layering, memory budgeting, SQL semantics, and
error taxonomies, see [architecture.md](architecture.md), [memory-and-io.md](memory-and-io.md),
[sql-and-types.md](sql-and-types.md), [query-execution.md](query-execution.md), and
[crates-and-errors.md](crates-and-errors.md).

## 1. Event-Driven Server Runtime & Lifecycle

`rizzdb-server` runs a synchronous, zero-`tokio`, zero-`unsafe` event-driven server runtime
([ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md),
[ADR-0110](../adr/0110-event-driven-server-runtime-pre-auth.md)) built on `rustix::event::poll`,
Unix self-pipes (`UnixStream::pair()`), and `signal-hook` (`low_level::pipe::register`) for
`SIGTERM`/`SIGINT`:

- **Single reactor ([`reactor.rs`](../../crates/rizzdb-server/src/reactor.rs)):** One `rizzdb-reactor` thread polls the shutdown wake pipe, the
  `pgwire` TCP listener, the optional HTTP ops listener, and non-blocking pre-auth sockets.
- **Resilient accept loops:** Both the `pgwire` and HTTP listeners retry transient `accept()` errors
  (`EMFILE`, `ENFILE`, `ECONNABORTED`, `ECONNRESET`, `Interrupted`) with bounded exponential backoff
  (`5 ms` -> `100 ms`), throttled stderr diagnostics, and the `rizzdb_server_accept_errors_total`
  counter; only server shutdown exits the loop.
- **Pre-auth `CancelRequest` fast-path:** Cleartext `CancelRequest` packets (when `!require_tls`;
  ignored when `TlsConfig::require_tls` is enabled) are serviced inline in `rizzdb-reactor` before
  `max_connections` / `max_pre_auth_connections` gating, using a dedicated bounded fast-lane
  allowance (`FAST_LANE_CAP = 64`, `FAST_LANE_TIMEOUT = 2 s`) so slowloris pre-auth saturation
  cannot starve cancellation. Each connection's non-zero 32-bit `BackendKeyData` cancel secret is
  generated from the OS CSPRNG (`scram::random_cancel_key`) and verified in constant time. Zero
  shared or engine locks are held across pre-auth I/O or timeouts.
- **Zero-tick idle wait & safe disconnect probing:** Authenticated sessions wait for the next wire
  frame via `poll([tcp_fd, wake_rx], exact_deadline)` rather than periodic `SO_RCVTIMEO` ticks.
  Disconnect checks use `rustix::net::recv` with `MSG_PEEK | MSG_DONTWAIT`, never toggling shared
  `O_NONBLOCK` socket flags.
- **Two-phase `SIGTERM` drain (`ShutdownPhase`; [ADR-0133](../adr/0133-two-phase-sigterm-drain-and-readiness-probe.md)):** Server lifecycle transitions through `Running`,
  `Draining`, and `ShuttingDown`:
  1. First `SIGTERM` (or `ServerHandle::shutdown()`) enters `Draining`: `/readyz` flips to
     `503 Service Unavailable`, new logins fail with SQLSTATE `57P01`, idle sessions wake and close
     immediately, and active queries/transactions get up to `shutdown_drain_timeout`
     (`--shutdown-drain-secs`, default `30 s`) to finish cleanly.
  2. When the drain window expires—or immediately on a second `SIGTERM` or `SIGINT`—the server
     enters `ShuttingDown`, cancelling remaining sessions and cooperative maintenance commands
     (`BACKUP`, `VERIFY`, `CHECKPOINT`, `COMPACT`) and calling `Database::close()`.
- **HTTP ops endpoints (`metrics_addr` / `--metrics-listen`):** Serves `/healthz` (`200 OK`),
  `/readyz` (`200 OK` only in `Running`, `503 Service Unavailable` otherwise), `/metrics`
  (Prometheus text), and `/metrics.json` (JSON snapshot including process, cgroup, storage, and
  memory-pressure telemetry; directory/FD walks cache with `SLOW_STATS_TTL = 5 s` so scrapes stay
  O(1)).
- **Modular protocol layer & panic teardown:** Connection handling is partitioned into
  [`protocol/`](../../crates/rizzdb-server/src/protocol/) (`mod`, `conn`, `session`, `auth`, `control`, `simple`, `extended`, `prepared`, `portal_stream`). A panic at
  the connection boundary is caught, logged to stderr, drops `SessionState` immediately (rolling
  back any `OwnedTxn` and releasing its MVCC snapshot pin), emits `FATAL XX000` only if
  `!stream.is_broken()`, and closes the socket without reusing session state. Structured stderr
  event lines record startup recovery, auth/TLS failures, saturation, timeouts, and broken
  disconnects.

## 2. Wire Framing, Strict UTF-8 & Protocol Semantics

- **Atomic framing ([`wire/`](../../crates/rizzdb-server/src/wire/) (`mod`, `frame`, `transport`)):** `write_msg` emits `[tag, len, payload]`
  atomically without an unmetered full-frame heap copy for payloads `> 512` bytes.
  `ClientStream::check_write_abort` never returns `ErrorKind::Interrupted` (which `Write::write_all`
  would silently retry): `CancelRequest` maps to `ConnectionAborted`, and statement timeout maps to
  `TimedOut` while latching `ClientStream::statement_timed_out()`.
- **Poison-on-partial-write:** Any write or flush error in `write_all_checked` or
  `flush_inner_checked` (including TLS flush retries) latches `ClientStream.broken = true`
  (`is_broken()`). Subsequent writes/flushes fail immediately with `BrokenPipe`, and the protocol
  layer treats `pgwire_write`, `copy_out_*`, and `stream.is_broken()` as connection-fatal
  disconnects without emitting `ErrorResponse` or `ReadyForQuery` onto a half-flushed frame.
- **Strict UTF-8 & NUL rejection (`Error::InvalidEncoding`, SQLSTATE `22021`):** All wire cstrings,
  startup packets, Simple Query payloads, text and binary-text parameters, and GUC names/values
  reject invalid UTF-8 and embedded `\0` bytes with `22021`; non-UTF8 startup `client_encoding` is
  rejected at connect. Backend cstring emitters strip/sanitize `\0`.
- **Extended Query & `COPY` framing:**
  - `handle_parse` validates `split_single_extended_statement` before control-command or SQL
    dispatch, rejecting multi-statement strings in Extended Query `Parse` frames with `42601`
    (`"cannot insert multiple commands into a prepared statement"`).
  - Stray `CopyData`/`CopyDone`/`CopyFail` frames outside `COPY` are silently ignored; unknown
    frontend tags set `skip_until_sync = true` without emitting a premature `ReadyForQuery` and
    format tags safely without raw bytes.
  - `StatementKind::Sql::cached_desc` is keyed by `BindEnvKey { catalog_version, time_zone, search_path }`.
  - `COPY FROM STDIN` wire desynchronization uses typed `CopyError::{Engine(Error), Desync(Box<Error>)}`
    ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)). `COPY TO STDOUT`
    ([`copy/copy_to.rs`](../../crates/rizzdb-server/src/copy/copy_to.rs)) stages output in metered `TrackedBuf` buffers. `COPY ... WITH (NULL ...)`
    rejects `\r`, `\n`, the `DELIMITER` byte (all formats), and the `QUOTE` byte (CSV) with
    `Error::InvalidParameterValue` (`22023`).
- **Single SQL scanner (`rizzdb_sql::scanner`):** `split_sql_statements`,
  `strip_leading_sql_comments`, `peek_leading_sql_keyword`, `strip_sql_comments`, and
  `scan_parenthesized_sql` handle `'...'`, `E'...'`, `"..."`, `$tag$...$tag$` dollar quotes, `--`,
  and nested `/* ... */` comments as the sole SQL scanner shared by `rizzdb-sql`, `rizzdb-query`,
  and `rizzdb-server` ([ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0135](../adr/0135-pgwire-default-and-multi-protocol-server.md)).

## 3. Pull-Based Resumable Portals & Embedded Facade Parity

- **`StreamingPortal` for `PORTAL_ONE_SELECT` ([`protocol/portal_stream.rs`](../../crates/rizzdb-server/src/protocol/portal_stream.rs)):** On
  `Execute(max_rows > 0)` for a read-only `SELECT` over a clean snapshot (`!tx.has_writes() &&
  !tx.has_staged_ddl()`), `handle_execute` opens an owned `'static` read-only `OwnedTxn` at the
  exact snapshot timestamp (`Session::read_at(tx.snapshot_ts())` inside a transaction, or
  `Session::begin_read_only()` outside) and drives `PreparedSql::stream_query` lazily behind a
  demand-driven `Mutex + Condvar` batch channel (zero `unsafe`). Each `Execute(max_rows)` slices
  exact `max_rows` rows from the single in-flight metered `ResultBatch` and emits `PortalSuspended`
  without peeking ahead ([ADR-0078](../adr/0078-physical-execution-is-push-pipelines-of-sources.md),
  [ADR-0080](../adr/0080-explicit-query-context-one-memory-reservation.md)).
- **Fallback & teardown bounds:** Streaming portals are capped at `MAX_STREAMING_PORTALS_PER_CONN =
  4` and `max_connections * 2` server-wide. Dirty transactions, DML `RETURNING`, locking `SELECT`,
  utility commands, and portals beyond the cap use metered `FillPortalStore` (`PortalResult::Rows`)
  so side effects complete atomically before fetch. Closing/dropping a portal or ending/aborting the
  transaction cancels the channel and joins the producer synchronously, releasing its `SnapshotPin`
  and `MemoryReservation` immediately.
- **Metered `Bind` & timed `Parse`/`Describe`:** `handle_bind` reserves decoded parameter bytes
  against `QueryMemoryPool` and `SessionMemoryPool`, holding RAII reservations on `StoredPortal`.
  `handle_parse` and `handle_describe` enforce `statement_timeout` (`57014`).
- **Embedded facade parity ([`crates/rizzdb/src/lib.rs`](../../crates/rizzdb/src/lib.rs)):** `Connection` wires `SessionGucs`
  (`search_path`, `SET`/`SET LOCAL`/`RESET`/`SHOW`/`DISCARD`) and a cooperative
  `cancel_handle() -> Arc<AtomicBool>` into every `Statement` and `run_prepared_sql`.
  `Database::{bulk_load_with_mode, insert_rows_with_durability, fts_search}` honor `QueryMemoryPool`
  and `statement_timeout`.

## 4. Authentication, TLS & Read-Only Principal Perimeter

- **Fail-closed startup & methods (`AuthConfig`, `AuthMethod`):** `AuthMethod::ScramSha256` is the
  default (`--auth-method scram|cleartext`; `Cleartext` is opt-in for legacy clients). Empty
  passwords (`RIZZDB_PASSWORD=""`, `--password ""`, empty `--password-file`, empty
  `AuthConfig.password`) fail closed at startup. Binding a non-loopback address without auth, or
  enabling `cleartext` without `require_tls`, emits a loud stderr warning.
- **Pre-derived `ScramVerifier` & constant-time verification ([`scram.rs`](../../crates/rizzdb-server/src/scram.rs)):** `Server::start` builds
  `RuntimeAuth` once at startup, deriving `(16 B salt, SCRAM_ITERATIONS = 4096 PBKDF2-HMAC-SHA-256,
  StoredKey, ServerKey)` plus a 32-byte per-instance `mock_nonce`, and pre-hashing expected
  usernames and `Cleartext` passwords into fixed 32-byte SHA-256 digests so plaintext passwords are
  dropped immediately. Login verification is O(1) HMAC/SHA-256 (`ClientKey = ClientProof XOR
  HMAC(StoredKey, AuthMessage)`, checking `SHA256(ClientKey) == StoredKey` via `constant_time_eq`
  with `core::hint::black_box` barriers). RFC 5802 §5.1 parsing rejects non-empty GS2 `authzid`,
  mandatory `m=` extensions, and duplicate `r=`/`c=` attributes, and uses `checked_add` on SCRAM
  framing and `Bind` offsets.
- **Anti-enumeration & multi-principal auth (`PrincipalMode`):** `ServerConfig::readonly_auth`
  (`--readonly-user`) configures an optional secondary read-only principal (requiring an explicit
  primary `--user`, distinct non-empty usernames, non-empty passwords, and matching `AuthMethod`).
  `RuntimeAuth` evaluates all configured principals without short-circuiting, returning
  `PrincipalMode::{ReadWrite, ReadOnly}`. Unknown usernames receive a deterministic
  `mock_salt = SHA256(username || mock_nonce)[..16]` with `doomed = true` and complete the full
  SCRAM round-trip before failing with `28P01`, preventing timing or salt enumeration oracles.
- **Engine-enforced read-only latch & declarative `GucMeta`:** `PrincipalMode::ReadOnly` sets an
  immutable `principal_read_only` latch on `SessionGucs` (`transaction_read_only = on`,
  `default_transaction_read_only = on`, `allow_maintenance = false`). All GUC mutations route
  through `SqlSession::{set_guc, reset_guc, reset_all_gucs}` (no raw `gucs_mut()` escape hatch)
  backed by declarative `GucMeta` where `TransactionReadOnly` carries `no_reset: true,
  no_reset_all: true` (`RESET transaction_read_only` / `SET transaction_read_only = DEFAULT` fail
  with `0A000`; `RESET ALL` / `DISCARD ALL` skip `transaction_read_only`). Attempts to disable
  `[default_]transaction_read_only` or execute `BEGIN READ WRITE` / `SET TRANSACTION READ WRITE`
  fail with `Error::PermissionDenied` (`42501`) for read-only principals (and `25001` once a
  snapshot is active in a read-only transaction). Sequence mutations (`nextval`/`setval`) under
  read-only or historical (`read_at`) transactions and maintenance commands (`CHECKPOINT`,
  `COMPACT`, `BACKUP`, `VERIFY`) under `effective_transaction_read_only()` fail with
  `Error::ReadOnlyTransaction` (`25006`).
- **TLS & `SCRAM-SHA-256-PLUS`:** Behind the default-on `tls` feature (`rustls` + `ring`),
  `TlsConfig::build_rustls` caches the RFC 5929 `tls-server-end-point` leaf certificate hash
  (`scram::tls_server_end_point_hash`; X.509 DER parsing stays compiled without `feature = "tls"` so
  fuzzers always exercise it). Over TLS, `AuthenticationSASL` advertises `["SCRAM-SHA-256-PLUS",
  "SCRAM-SHA-256"]`: `-PLUS` requires GS2 `p=tls-server-end-point` and verifies
  `c = base64(gs2_header || cert_hash)`, while plain `SCRAM-SHA-256` over TLS accepts GS2 `n` and
  rejects `y` (RFC 5802 §6 downgrade protection). Per-connection TLS heap state is admitted and
  metered via `TrackedTlsConn` (`TLS_CONN_ESTIMATED_BYTES = 7_680` in `MemoryClass::Query`;
  [ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).

## 5. Safe Default Limits, Cgroup Auto-Sizing & Memory Pressure

| Parameter / Constant | Default | Scope & Enforcement |
| --- | --- | --- |
| `DEFAULT_MAX_CONNECTIONS` | `128` | Concurrent authenticated sessions (`ServerConfig::max_connections`). |
| `DEFAULT_MAX_PRE_AUTH_CONNECTIONS` | `32` | Isolated pre-auth handshake slots (`--max-pre-auth-connections`). |
| `FAST_LANE_CAP` / `FAST_LANE_TIMEOUT` | `64` / `2 s` | Dedicated reactor lane for cleartext `CancelRequest`. |
| `DEFAULT_AUTH_TIMEOUT` | `10 s` | Startup + TLS upgrade + auth deadline. |
| `DEFAULT_CONNECTION_TIMEOUT` | `3600 s` | Idle session disconnect (`0` disables in CLI). |
| `DEFAULT_IDLE_IN_TRANSACTION_TIMEOUT` | `300 s` | Rolls back stalled transactions to release MVCC pins (`0` disables). |
| `DEFAULT_STATEMENT_TIMEOUT` | `30 s` | Combined via `min` with `DatabaseConfig::statement_timeout`; covers `Parse`/`Describe`/`Execute`. |
| `DEFAULT_SHUTDOWN_DRAIN_TIMEOUT` | `30 s` | Two-phase `SIGTERM` drain window (`--shutdown-drain-secs`). |
| `DEFAULT_QUERY_MEMORY_LIMIT` | `32 MiB` | Shared `QueryMemoryPool` when unset on `Database` (matches default 256 MiB engine `MemoryClass::Query` share). |
| `session_memory_limit` | Auto-scaled | Global `SessionMemoryPool`: `min(query_cap / 2, total_budget / 8)` clamped to `[64 KiB, 256 MiB]`. |
| `MAX_STARTUP_MESSAGE_LEN` / `MAX_MESSAGE_LEN` | `64 KiB` / `16 MiB` | Pre-auth vs. post-auth wire packet byte caps. |
| `MAX_STATEMENTS_PER_CONN` / `MAX_PREPARED_BYTES_PER_CONN` | `256` / `4 MiB` | Per-connection prepared-statement limits (`53200`). |
| `MAX_PORTALS_PER_CONN` / params / results | `64` / `16 MiB` / `16 MiB` | Per-connection portal count, decoded params, and suspended result caps. |
| `MAX_STREAMING_PORTALS_PER_CONN` | `4` | Per-connection streaming portal cap (`max_connections * 2` server-wide). |

- **Cgroup-aware CLI auto-sizing ([`system.rs`](../../crates/rizzdb-server/src/system.rs)):** `ResourceLimits::detect()` probes Linux cgroup
  v2 (`memory.max`, CPU quota/cpuset), cgroup v1 (`memory.limit_in_bytes`), and `/proc/meminfo`,
  computing `effective_memory_bytes = min(host_total, cgroup_limit)` and `effective_cpus`.
  Unset CLI budgets auto-size `memory_budget` to 60% of effective RAM (floor `32 MiB`, or `8 MiB` in
  `< 64 MiB` containers), `soft_memory_limit_bytes` to 80% of effective RAM, and maintenance workers
  to `1..=4`.
- **Memory-pressure watchdog ([`pressure.rs`](../../crates/rizzdb-server/src/pressure.rs)):** `MemoryPressureController` and `WatchdogThread`
  monitor live heap against `soft_memory_limit_bytes`, shedding load or cancelling victim queries
  with `CancelKind::MemoryPressure` (`53200`). Cleanup/txn-ending control commands (`COMMIT`,
  `ROLLBACK`, `ROLLBACK TO`, `RELEASE`, `DEALLOCATE`, `DISCARD`, `CLOSE ALL`) bypass memory-pressure
  admission so sessions can always release locks and memory.

## 6. Engine-Wide Security Invariants & Trust Boundaries

Five architectural invariants ([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md))
govern core and server trust boundaries:

1. **Version-gated caches, never caller-driven invalidation:** Cached SQL plans, write templates,
   prepared-statement memos, and view expansions validate `(engine_id, CatalogVersion)` (plus
   `search_path` / `ColumnId`) at a single execution entry gate rather than relying on DDL sites to
   invalidate caches manually.
2. **Pre-auth isolation:** Pre-auth wire handlers (`Startup`, `SSLRequest`, `CancelRequest`,
   `SCRAM`) hold zero shared or engine locks across I/O or timeouts and enforce bounded packet sizes
   (`64 KiB`), concurrency (`32`), auth timeouts (`10 s`), and O(1) credential verification.
3. **Single SQL quoting authority:** `rizzdb_core::sql_ident` (re-exported by `rizzdb-sql` and
   `rizzdb-query`) is the sole authority for identifier quoting (`quote_sql_ident*`,
   `quote_qualified_ident_if_needed`, canonical reserved-keyword tables) across view deparsing,
   `pg_catalog`, `COPY`, `CHECK` rewriting, `SERIAL` defaults, `QUOTE_IDENT`, and `FORMAT('%I',
   ...)`. `QUOTE_IDENT` and `FORMAT('%I', ...)` pre-reserve `quoted_sql_ident_len` against the
   active `MemoryBudget` before allocating.
4. **Single authorization gate & zero SQL-to-host-FS escape:** SQL statements and connection options
   never read, write, or execute arbitrary host paths (no `COPY ... PROGRAM`, no user-controlled
   keylog/output paths, no unsandboxed native extensions).
   - Over `pgwire`, `CHECKPOINT`, `COMPACT`, `VERIFY DATABASE`, and `BACKUP TO` require
     `allow_maintenance = true` (`--allow-maintenance`, else `42501`).
   - `BACKUP TO` additionally requires `backup_root` (`--backup-root`, else `0A000`) and confines
     Unix targets via `StdVfs::open_confined_backup_dir` inside `rizzdb-log`'s single `Vfs` seam
     ([ADR-0011](../adr/0011-deterministic-io-and-simulation.md), zero `unsafe`): paths are traversed
     component-wise with `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` and `mkdirat` rooted at
     `backup_root`'s open directory descriptor, `HELD_LOCKS` keys on `(dev, ino)`, and non-empty
     targets (including non-file entries via `list_other()`) fail with `DatabaseExists` without
     creating extra directories or `LOCK`.
   - `BACKUP TO` and `VERIFY DATABASE` share `enter_maintenance_control_query`
     ([`protocol/control.rs`](../../crates/rizzdb-server/src/protocol/control.rs)) for `pressure.enter_query(...)` tracking and cooperative cancellation
     through `EngineInner::{backup_with_cancel, verify_with_cancel}` (keeping
     `VerifyResources::try_claim_lock_free` strictly atomic).
5. **CSPRNG, HashDoS defense & metered untrusted decoding:**
   - **OS CSPRNG:** `StdVfs::random_u64` and `SimVfs::new_ephemeral()` (`Database::in_memory_with`)
     read `getrandom::fill` (failing loudly on RNG errors), while `SimVfs::new(seed)` remains
     strictly deterministic. All production statement entry points route through
     `Statement::enter_in_txn` / `Statement::attach_engine`.
   - **Three-tier hybrid hashing:** (a) shared cross-session `PlanCache::with_seed` uses `#![no_std]`
     keyed SipHash-1-3 (`SipMap`) seeded from 128-bit `Vfs::random_u64()` and skips SQL `> 64 KiB`;
     (b) per-query untrusted-data hash tables (`TrackedHashMap::new_query`, `HashJoin`, `GROUP BY`,
     `DISTINCT`, `UNION`, recursive CTE dedup, correlated memos, `InValueSet`, spill partitioning)
     use per-statement keyed `FoldHasher` (`FoldMap`/`FoldSet`, non-invertible `u128` folded
     multiply, non-zero odd multiplier guard, length mixing) derived via `sip_hash_13(engine_seed,
     stmt_nonce)` with periodic cancel polling; (c) trusted internal ID maps (`TableId`, `ColumnId`,
     `RowId`, catalog metadata) use unkeyed `FxMap`.
   - **Metered decoding & static ratchet:** `ArrayVal::decode_values_metered`, metered JSON SRFs
     (`json_array_elements`, `json_object_keys`, `json_each`, `TapeValue::to_text_value_metered`),
     per-256-token cancel polling in `parse_value_into_tape`, `MAX_SELECTIVITY_LITERAL_BYTES`
     (`64 KiB`), and `LOWER`/`UPPER` UTF-8 expansion pre-reservation (`s.len() + 2 *
     non_ascii_bytes`) bound untrusted decoding. `cargo xtask check-disallowed`
     (`unmetered_decode_calls`) forbids unannotated production `JsonTape::parse(...)` and
     `.decode_values()` calls (requiring `// alloc-bounded: <reason>`), and
     `Resources::tracked_resources()` asserts `sr.is_some() || !self.metered()`. Every major
     trust-boundary change requires a dedicated adversarial security review alongside fuzzing.
