---
status: triaged
---

# Blind Adversarial Trust-Boundary Audit (2026-12-24)

**Scope:** `crates/rizzdb-server/src/`, `crates/rizzdb/src/`, and `crates/rizzdb-query/src/session.rs`
**Protocol:** Independent read-only auditor (`ADR-0105`, `MS-0024` EC-2c) with zero access to prior reviews, issues, milestones, or git history.

## Confirmed Findings (9 total: 1 P0, 7 P1, 1 P2)

### 1. [P0] `QueryMemoryPool` bypass in `COPY FROM STDIN` wire reader & drain
- **Location:** `crates/rizzdb-server/src/copy.rs` (`CopyWireIter::next`, `CopyWireIter::drain_until_done`)
- **Defect:** Both paths call `try_read_message_poll`, which passes `query_pool: None` to `try_read_message_metered`. A client streaming 16 MiB `CopyData` frames allocates the frame body outside `QueryMemoryPool` (up to 32 MiB peak alongside `parser.buf`), and error draining allocates every remaining frame on the heap.
- **Class Fix:** Use `try_read_message_metered(..., self.query_pool)` in `CopyWireIter::next` (propagating `frame.oom` cleanly) and a zero-allocation `try_drain_message_poll` (stack-buffer drain) in `CopyWireIter::drain_until_done`.

### 2. [P1] RFC 5929 `tls-server-end-point` hardcodes SHA-256
- **Location:** `crates/rizzdb-server/src/scram.rs` (`tls_server_end_point_hash`), `crates/rizzdb-server/src/lib.rs`, `crates/rizzdb-server/src/protocol/auth.rs`
- **Defect:** `tls_server_end_point_hash` unconditionally computes SHA-256 over the leaf certificate DER. Per RFC 5929 §4.1, certificates signed with MD5 or SHA-1 use SHA-256, while certificates signed with SHA-384 or SHA-512 must use SHA-384 or SHA-512 respectively; advertising `SCRAM-SHA-256-PLUS` with a mismatched hash breaks compliant clients (e.g., `libpq`).
- **Class Fix:** Parse the leaf X.509 certificate's `signatureAlgorithm` OID from DER; compute SHA-256 for SHA-256/SHA-1/MD5-signed certificates, and omit advertising `SCRAM-SHA-256-PLUS` (falling back safely to `SCRAM-SHA-256`) if the certificate uses an unsupported signature hash (or compute SHA-384/SHA-512 when available).

### 3. [P1] `statement_timeout`, `CancelRequest`, and disconnect checks bypassed on Parse/Describe/Simple/StreamingPortal
- **Location:** `crates/rizzdb-server/src/protocol/extended.rs` (`handle_parse`, `describe_bound_statement`), `crates/rizzdb-server/src/protocol/simple.rs` (`execute_simple_statement`), `crates/rizzdb-server/src/protocol/portal_stream.rs` (`StreamingPortal::try_start`, `PortalChannel::pull_next`)
- **Defect:**
  - `handle_parse` and `execute_simple_statement` construct a bare `Statement::new().metered(...)` without `deadline`, `cancel_flag`, or `disconnect_check`.
  - `describe_bound_statement` calls `session_statement(state, None)` instead of passing the active `statement_timeout` deadline.
  - `StreamingPortal::try_start` omits `.with_disconnect_check(...)` on the background worker's `Statement`, and `pull_next` does not check peer disconnect while waiting on a slow batch.
- **Class Fix:** Use `session_statement(state, deadline)` across `handle_parse`, `execute_simple_statement`, and `describe_bound_statement`; wire the non-mutating disconnect check hook into `StreamingPortal::try_start` and `pull_next`.

### 4. [P1] `handle_bind` silently swallows OOM / cancel / timeout from `describe_statement_with_params`
- **Location:** `crates/rizzdb-server/src/protocol/extended.rs` (`handle_bind`)
- **Defect:** `Err(_) => None` swallows `Error::MemoryBudgetExceeded` and `Error::QueryCancelled` during lazy parameter type inference in `Bind`.
- **Class Fix:** Propagate `Error::MemoryBudgetExceeded` and `Error::QueryCancelled` (in addition to `RESULT_SHAPE_CHANGED`).

### 5. [P1] Two-phase `SIGTERM` drain TOCTOU race before `AuthenticationOk`
- **Location:** `crates/rizzdb-server/src/protocol/conn.rs`
- **Defect:** A worker checks `runtime.phase() != ShutdownPhase::Running`, then calls `runtime.try_acquire_active()`. If `SIGTERM` transitions `phase` to `Draining` in between, the worker can still send `AuthenticationOk` and enter the session loop during drain.
- **Class Fix:** Re-check `runtime.phase() != ShutdownPhase::Running` after acquiring `_active_guard`, dropping the guard and returning `57P01` if shutdown/drain started concurrently.

### 6. [P1] HTTP ops/metrics endpoint closes socket before draining request headers
- **Location:** `crates/rizzdb-server/src/lib.rs` (`handle_metrics_connection`)
- **Defect:** The handler stops reading after the first `\n` (request line) and immediately writes the response and drops the socket. When remaining request headers remain unread in the kernel receive buffer, Linux sends a TCP `RST` on close, which can truncate the HTTP response for strict clients/probes.
- **Class Fix:** Read until `\r\n\r\n` (or `\n\n`) up to a 4 KiB cap within a bounded timeout before writing the response.

### 7. [P1] Embedded `Connection` GUC parity gaps
- **Location:** `crates/rizzdb/src/lib.rs` (`Connection::{set_guc, reset_guc, execute, execute_guc_sql}`)
- **Defect:**
  - `RESET statement_timeout`, `RESET ALL`, and `DISCARD ALL` reset `statement_timeout` to `None` (or leave it unchanged) instead of restoring `DatabaseConfig::statement_timeout`.
  - `SET LOCAL` outside an explicit transaction mutates session state instead of being a no-op (unlike `pgwire`).
  - `Connection::execute` does not reject GUC statements with `25P02` when inside an aborted transaction.
  - `execute_guc_sql` does not strip leading SQL comments before keyword dispatch, and lacks `SET TIME ZONE`, `SET NAMES`, `RESET TIME ZONE`, `SHOW TIME ZONE`, and `SHOW TRANSACTION ISOLATION LEVEL`.
- **Class Fix:** Store `default_statement_timeout` on `Connection` and restore it on `RESET`/`DISCARD ALL`; enforce `local && !self.sql.in_explicit_block()` no-op; enforce `check_not_aborted(false)?` before `execute_guc_sql`; strip leading SQL comments and support the standard PG `TIME ZONE` / `NAMES` / `TRANSACTION ISOLATION LEVEL` forms.

### 8. [P1] Embedded facade `prepare_sql_with` & `bulk_load`/`insert_rows` cancel/memory bounds
- **Location:** `crates/rizzdb/src/lib.rs` (`Database::{query, prepare}`, `Connection::{prepare, execute, query, bulk_load, insert_rows}`)
- **Defect:** `prepare_sql` is called without `&self.statement()` (bypassing memory/cancel/timeout bounds during parsing), `bulk_load` FK path and `insert_rows` fast path do not check `statement.check_now()?`, and `deferred_rows` in `bulk_load` is not metered against `query_pool`.
- **Class Fix:** Use `rizzdb_query::prepare_sql_with(sql, &self.statement())` on all embedded prepare/execute/query paths; check `statement.check_now()?` per batch in `bulk_load` and `insert_rows`; meter `deferred_rows` in `bulk_load` via `query_pool`.

### 9. [P2] Shadowed `default_transaction_read_only` match arm in `SessionGucs`
- **Location:** `crates/rizzdb-query/src/session.rs`
- **Defect:** An earlier `"default_transaction_read_only"` arm shadows the comprehensive `"default_transaction_read_only" | "transaction_read_only"` arm, rejecting valid PostgreSQL boolean aliases (`no`, `f`, `default`) and returning `0A000` instead of `22023` (`InvalidParameterValue`) for garbage values.
- **Class Fix:** Remove the shadowed earlier arm so the unified arm handles all PostgreSQL boolean aliases and invalid-value diagnostics consistently.

## Triage

All 9 findings (1 P0, 7 P1, 1 P2) were confirmed and resolved as a class with regression tests in `ISS-3hfx` (`MS-0024`).
