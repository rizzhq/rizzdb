# ADR-0105 — Security invariants: trust boundaries, pre-auth isolation, and cache/quoting safety

- **Status:** accepted
- **Created:** 2026-12-23
- **Amends:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0038](0038-vfs-directory-lock-and-export.md), [ADR-0040](0040-online-backup.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0054](0054-sql-checkpoint-and-compact-maintenance.md), [ADR-0055](0055-server-scram-sha-256-auth-and-safe-default.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0092](0092-online-consistency-checker-and-background.md), [ADR-0103](0103-engine-scoped-sql-plan-and-write-template-caches.md)
- **Amended by:** [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)
- **Related:** [ADR-0028](0028-counting-allocator-for-rizzdb-memory.md), [ADR-0100](0100-atomic-pgwire-framing-poison-on-partial-write.md), [ADR-0110](0110-event-driven-server-runtime-pre-auth.md), [ADR-0111](0111-pre-derived-scram-sha-256-plus-verifiers-anti.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md)

## Context

Large-scale AI-assisted security audits of PostgreSQL in 2025–2026 surfaced a surge of long-lived
vulnerabilities (96 CVEs in 2026 alone) across four recurring structural fault lines:

1. **Stale cached type/plan state across DDL** (e.g., `CVE-2026-6460`, type confusion after
   `ALTER ... SET DATA TYPE`).
2. **Pre-authentication lock/timeout interactions** (e.g., `CVE-2026-116322`, timing a
   `CancelRequest` against `authentication_timeout` while holding a spinlock to force a restart).
3. **Parsing ↔ deparsing / quoting boundaries** (e.g., `CVE-2025-1094` invalid UTF-8 quoting,
   `CVE-2025-8715` newlines in object names, `CVE-2026-15741` expression deparsing).
4. **Scattered authorization checks and SQL-driven host filesystem access** (e.g., `CVE-2026-6471`
   missing authorization in logical decoding, `CVE-2026-14661` arbitrary file append via
   `sslkeylogfile`, and unsandboxed native C extensions).

RizzDB's workspace-wide `#![deny(unsafe_code)]` ([ADR-0028](0028-counting-allocator-for-rizzdb-memory.md)) and release `overflow-checks = true`
eliminate the C memory-corruption-to-RCE escalation path, but the underlying logical, cache-drift,
DoS, quoting, and trust-boundary defect classes still apply as silent wrong results, panics, or
availability/isolation failures.

## Decision

Codify five architectural security invariants enforced across core subsystems and upcoming server,
replication, RBAC, and extension milestones:

1. **Version-gated caches, never caller-driven invalidation:** Every cached SQL plan, write
   template, prepared-statement memo, and view expansion validates `(engine_id, CatalogVersion)`
   (plus `ColumnId` / schema metadata where applicable) at a single execution entry gate
   ([ADR-0103](0103-engine-scoped-sql-plan-and-write-template-caches.md)), rather than relying on every DDL path to manually invalidate caches. Stateful SQL
   fuzzing (`sql_structured`) must cover `prepare/cache → ALTER/DROP/REPLACE VIEW/ROLLBACK TO
   SAVEPOINT → execute` sequences against an uncached oracle.
2. **Pre-auth isolation:** Pre-authentication wire paths (`Startup`, `SSLRequest`, `CancelRequest`,
   `SCRAM` handshake) must never hold shared or engine locks across I/O or timeouts and must
   enforce bounded memory, frame sizes, and concurrency before authentication completes.
3. **Single quoting authority:** All SQL identifier/literal serialization and deparsing (views,
   `COPY`, `EXPLAIN`, future dump/export) must route through one centralized quoting helper backed
   by round-trip property/fuzz tests over hostile inputs (quotes, newlines, NULs, invalid UTF-8,
   comment and statement delimiters).
4. **Single authorization gate & zero SQL-to-host-FS escape:** Future multi-user RBAC, replication
   replication, and extension features must enforce authorization at one centralized entry gate
   rather than ad-hoc per-operator checks. SQL statements and connection options must never read,
   write, or execute arbitrary host filesystem paths (no `COPY ... PROGRAM`, no user-controlled
   keylog/output paths). Future extensions must never load unsandboxed native code
   into the database process.
5. **Adversarial trust-boundary audits:** Every milestone that introduces or rewrites a trust
   boundary (network/auth runtime, replication, future RBAC/extensions)
   and the v1.0 release gate require a dedicated adversarial security review alongside automated
   fuzzing.

## Alternatives considered

- **Rely on Rust memory safety and ad-hoc issue-by-issue fixes:** Insufficient—memory safety turns
  RCE into panics or wrong answers, and scattered invalidation or authorization checks inevitably
  drift as the SQL and server surface grows.
- **Add a separate security scorecard outside the subsystem readiness criteria:** Splits gating criteria;
  embedding trust-boundary invariants directly into Gate Dimension 2 keeps one weakest-link gate.

## Consequences

- Subsystem robustness reviews explicitly gate on these invariants, and the server runtime
  incorporates pre-auth lock/timeout isolation and adversarial pre-auth testing ([ADR-0110](0110-event-driven-server-runtime-pre-auth.md)).
- New cache, quoting, wire-protocol, or privilege surfaces require a single entry gate and
  corresponding hostile-input/fuzz coverage before reaching `Readiness >= 7.0`.

## Amendments

### 2026-12-30

Backed `StdVfs::random_u64` and ephemeral `SimVfs::new_ephemeral()` (`Database::in_memory_with`)
with the OS CSPRNG (`getrandom::fill`, failing loudly on RNG errors) rather than `RandomState`
or hardcoded seed `1`, while keeping `SimVfs::new(seed)` deterministic for simulation tests.
All production statement entry sites now route through `Statement::enter_in_txn` /
`Statement::attach_engine` so `COPY FROM STDIN` and utility snapshots never fall back to the
deterministic `default_random_u64()` counter.

### 2026-12-30

Established a three-tier hybrid hashing invariant against algorithmic-complexity HashDoS while
preserving [ADR-0011](0011-deterministic-io-and-simulation.md) simulation determinism and zero new dependencies:

1. **Shared cross-session `PlanCache`:** Uses pure-Rust `#![no_std]` keyed SipHash-1-3 (`SipMap`)
   seeded from the engine's 128-bit `Vfs::random_u64()` seed and skips caching SQL texts longer
   than 64 KiB (`65_536` bytes). Unseeded `PlanCache::new` is removed in favor of
   `PlanCache::with_seed`.
2. **Per-query untrusted-data operators:** `TrackedHashMap::new_query` / `TrackedHashSet` and
   operator tables over user data (`HashJoin`, `GROUP BY` incl. `GroupTable` and `SparseGroups`,
   `COUNT(DISTINCT)` and other `DISTINCT` aggregates, `PreAggJoin`, `DISTINCT`, `UNION`, recursive
   CTE dedup, correlated subquery memos, `InValueSet`, and spill partitioning) use per-statement
   keyed `FoldHasher` (`FoldMap` / `FoldSet`, non-invertible `u128` folded multiply, non-zero odd
   multiplier guard, length mixing) derived via `sip_hash_13(engine_seed, stmt_nonce)`, with
   periodic cooperative cancellation polling in rehash and grouping loops.
3. **Internal trusted ID maps:** Maps keyed strictly by internal identifiers (`TableId`,
   `ColumnId`, `RowId`, catalog metadata) retain zero-overhead unkeyed `FxMap`.

### 2026-12-30

Hardened `pgwire` `BACKUP TO` against authorization drift, filesystem TOCTOU symlink escapes, and
unbounded execution:

1. **Dual-gate authorization:** `BACKUP TO` over `pgwire` requires both `--allow-maintenance`
   (`check_maintenance_allowed`, SQLSTATE `42501`) and `--backup-root` (SQLSTATE `0A000`).
2. **Symlink-free Unix destination confinement:** Replaced `resolve_backup_dest` and post-creation
   `canonicalize` in `control.rs` (removing it from `DISALLOWED_ALLOW_FILES`) with
   `StdVfs::open_confined_backup_dir` inside `rizzdb-log`'s single `Vfs` seam ([ADR-0011](0011-deterministic-io-and-simulation.md), zero
   `unsafe`). Paths are traversed component-wise via `openat(..., O_DIRECTORY | O_NOFOLLOW |
   O_CLOEXEC)` and `mkdirat` rooted at `backup_root`'s open directory descriptor; subsequent `Vfs`
   calls operate on that descriptor directly, `HELD_LOCKS` is keyed by `(dev, ino)`, and non-empty
   targets (including non-file entries via `list_other()`) fail with `DatabaseExists` without
   creating extra directories or `LOCK`.
3. **Cooperative cancellation and tracking:** `BACKUP TO` registers with
   `state.pressure.enter_query(...)` and passes `shutdown`, `cancel_flag` (+ `cancel_slot.reason()`),
   and `statement_timeout` through `EngineInner::backup_with_cancel`, checking cancellation before
   locking `dest`, around the WAL seal, between exports, before syncing, and before manifest
   creation while preserving manifest-barrier cleanup.

### 2026-12-30

Consolidated SQL identifier quoting and hardened framing, auth, and wire-offset boundaries:

1. **Single `#![no_std]` SQL quoting authority:** Moved identifier quoting helpers and the
   canonical reserved-keyword lists into `rizzdb-core::sql_ident` (re-exported by `rizzdb-sql` and
   `rizzdb-query`), eliminating duplicates in `QUOTE_IDENT` (`rizzdb-funcs`), `FORMAT('%I', ...)`
   (`rizzdb-funcs`), `CHECK` rewriting (`rizzdb-core`), and `CREATE OR REPLACE VIEW` validation
   (`rizzdb-query`). `QUOTE_IDENT` and `FORMAT('%I', ...)` pre-reserve `quoted_sql_ident_len` bytes
   against the active `MemoryBudget` before allocating. Added explicit `TableRef::is_schema_qualified`
   and `parse_qualified_ident`-based sequence checks in view capture, and quoted `SERIAL` default
   sequence names with `quote_qualified_ident_if_needed` before single-quote escaping.
2. **`COPY NULL` framing validation:** `COPY ... WITH (NULL ...)` rejects `\r`, `\n`, the
   `DELIMITER` byte (all formats), and the `QUOTE` byte (CSV format) with
   `Error::InvalidParameterValue` (`22023`), matching PostgreSQL `copy.c`.
3. **SCRAM & `Cleartext` auth hardening:** Added `core::hint::black_box` barriers in
   `constant_time_eq`, pre-hashed expected usernames and `Cleartext` passwords into fixed 32-byte
   SHA-256 digests in `RuntimeAuth::from_config` (dropping plaintext `Cleartext` passwords and
   eliminating length/block-count timing leaks), rejected non-empty GS2 `authzid`, mandatory `m=`
   extensions, and duplicate `r=`/`c=` attributes (RFC 5802 §5.1), and used `checked_add` for
   SCRAM framing and `Bind` parameter offset bounds.

### 2026-12-30

Closed remaining unmetered JSON/array/case-folding paths and locked the defect class in CI:

1. **Metered decoding and per-token cancellation:** Added canonical
   `ArrayVal::decode_values_with_hooks` / `decode_values_metered` in `rizzdb-core` (reused by
   `rizzdb-funcs`, `cast_array`, and `agg_stats::decode_fraction`), threaded `Resources` into
   `json_array_elements`, `json_object_keys`, `json_each` (with `TapeValue::to_text_value_metered`
   and `json.len()` output pre-reservation), and `JsonbPathStatsBuilder::push_json`, polled
   cancellation every 256 tokens inside `parse_value_into_tape`, bounded static planner literals
   with `MAX_SELECTIVITY_LITERAL_BYTES` (64 KiB) plus lazy non-null iteration in
   `jsonb_selectivity::literal_text_array`, and reserved `s.len() + 2 * non_ascii_bytes` for
   `LOWER`/`UPPER` worst-case UTF-8 expansion.
2. **Static ratchet & `tracked_resources()` guard:** Added the fail-closed `unmetered_decode_calls`
   lint in `tools/xtask` (`cargo xtask check-disallowed`) forbidding unannotated production
   `JsonTape::parse(...)` and `.decode_values()` calls (including `<T>::` qself, UFCS, and macro
   inputs) unless explicitly bounded and annotated with `// alloc-bounded: <reason>`. Guarded the
   default `Resources::tracked_resources()` implementation with
   `debug_assert!(sr.is_some() || !self.metered())` so metered test stubs cannot silently fall
   back to `SharedResources::default()`.

### 2026-12-30

Unified maintenance control-command tracking and cooperative cancellation across `BACKUP TO` and
`VERIFY DATABASE`:

1. **Shared server harness:** Extracted `enter_maintenance_control_query` in
   `crates/rizzdb-server/src/protocol/control.rs` so both `ControlCommand::Backup` and
   `ControlCommand::Verify` register via `state.pressure.enter_query(...)` and share the same
   cooperative cancellation closure checking `state.shutdown` (`Shutdown`), `state.cancel_flag`
   paired with `cancel_slot.reason()` (`MemoryPressure` / `StatementTimeout` / `UserRequest`), and
   `deadline` (`StatementTimeout`).
2. **Engine propagation without breaking lock-freedom:** Added `EngineInner::verify_with_cancel`,
   threading `check_cancel` through `VerifyCtx` and `VerifyResources` while leaving
   `VerifyResources::try_claim_lock_free` strictly atomic (never invoking `check_cancel`, which may
   read the mutex-guarded cancellation reason) and avoiding mutation of caller-owned
   `cancel_flag` via `cancel_mirror` when `check_cancel` fails.

### 2026-12-23 — [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

Establishes the single canonical SQL identifier quoting authority (`quote_sql_ident*`) across view deparsing, `pg_catalog`, and `COPY`.

### 2026-12-31

Introduced an engine-enforced read-only wire principal and closed single-statement / read-only
bypass paths across `pgwire` and `SqlSession`:

1. **Multi-principal constant-time wire authentication (`ServerConfig::readonly_auth`):**
   `rizzdb-server` supports an optional secondary `--readonly-user` (`AuthConfig`) requiring an
   explicit primary `--user`, distinct non-empty usernames, non-empty passwords, and matching
   `AuthMethod`. `RuntimeAuth` evaluates all configured principals without short-circuiting over
   fixed-width SHA-256 digests (`Cleartext` and `SCRAM-SHA-256` with deterministic HMAC-derived
   mock-salt fallback for unknown users), returning `PrincipalMode::{ReadWrite, ReadOnly}` without
   username-enumeration timing or salt oracles.
2. **Immutable principal read-only latch & read-only enforcement:** `ReadOnly` principals set an
   immutable `principal_read_only` latch on `SessionGucs` (`transaction_read_only = on`,
   `default_transaction_read_only = on`, `allow_maintenance = false`). Attempts to disable
   `[default_]transaction_read_only` or execute `BEGIN READ WRITE` / `SET TRANSACTION READ WRITE`
   fail with `Error::PermissionDenied` (`42501`), while `RESET ALL` / `DISCARD ALL` preserve the
   latch. Sequence mutations (`nextval` / `setval`) under `transaction_read_only` or explicit /
   historical read-only transactions (`BEGIN READ ONLY`, `read_at`) and maintenance commands
   (`CHECKPOINT`, `COMPACT`, `BACKUP`, `VERIFY`) under `effective_transaction_read_only()` fail
   with `Error::ReadOnlyTransaction` (`25006`).
3. **Single-statement Extended Query `Parse`:** `handle_parse` validates `split_single_extended_statement`
   before control-command or SQL dispatch, rejecting multi-statement strings in PostgreSQL Extended
   Query `Parse` frames with `Error::Syntax` (`42601`, `"cannot insert multiple commands into a
   prepared statement"`).
