---
id: ADR-0105
title: "Security invariants: trust boundaries, pre-auth isolation, and cache/quoting safety"
status: accepted
created: 2026-12-23
issues: [IS-1xwh, IS-haea, IS-8rwr, IS-c6yr, IS-3vn1, IS-csc3]
---

# ADR-0105 — Security invariants: trust boundaries, pre-auth isolation, and cache/quoting safety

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

RizzDB's workspace-wide `#![deny(unsafe_code)]` (`ADR-0028`) and release `overflow-checks = true`
eliminate the C memory-corruption-to-RCE escalation path, but the underlying logical, cache-drift,
DoS, quoting, and trust-boundary defect classes still apply as silent wrong results, panics, or
availability/isolation failures.

## Decision

Codify five architectural security invariants enforced across core subsystems and upcoming server,
replication, RBAC, and extension milestones:

1. **Version-gated caches, never caller-driven invalidation:** Every cached SQL plan, write
   template, prepared-statement memo, and view expansion validates `(engine_id, CatalogVersion)`
   (plus `ColumnId` / schema metadata where applicable) at a single execution entry gate
   (`ADR-0103`), rather than relying on every DDL path to manually invalidate caches. Stateful SQL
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
   (`MS-0025`), and extension features must enforce authorization at one centralized entry gate
   rather than ad-hoc per-operator checks. SQL statements and connection options must never read,
   write, or execute arbitrary host filesystem paths (no `COPY ... PROGRAM`, no user-controlled
   keylog/output paths). Future extensions (`IS-0023`) must never load unsandboxed native code
   into the database process.
5. **Adversarial trust-boundary audits:** Every milestone that introduces or rewrites a trust
   boundary (network/auth runtime in `MS-0024`, replication in `MS-0025`, future RBAC/extensions)
   and the v1.0 release gate require a dedicated adversarial security review alongside automated
   fuzzing.

## Alternatives considered

- **Rely on Rust memory safety and ad-hoc issue-by-issue fixes:** Insufficient—memory safety turns
  RCE into panics or wrong answers, and scattered invalidation or authorization checks inevitably
  drift as the SQL and server surface grows.
- **Add a separate security scorecard outside `docs/readiness-rubric.md`:** Splits gating criteria;
  embedding trust-boundary invariants directly into Gate Dimension 2 keeps one weakest-link gate.

## Consequences

- `docs/readiness-rubric.md` Gate Dimension 2 (*Robustness & Failure Modes*) explicitly gates
  subsystems on these invariants, and `MS-0024` incorporates pre-auth lock/timeout isolation and
  adversarial pre-auth testing into the `server-ops` rewrite.
- New cache, quoting, wire-protocol, or privilege surfaces require a single entry gate and
  corresponding hostile-input/fuzz coverage before reaching `Readiness >= 7.0`.

## Amendments

### 2026-12-30, IS-1xwh

Backed `StdVfs::random_u64` and ephemeral `SimVfs::new_ephemeral()` (`Database::in_memory_with`)
with the OS CSPRNG (`getrandom::fill`, failing loudly on RNG errors) rather than `RandomState`
or hardcoded seed `1`, while keeping `SimVfs::new(seed)` deterministic for simulation tests.
All production statement entry sites now route through `Statement::enter_in_txn` /
`Statement::attach_engine` so `COPY FROM STDIN` and utility snapshots never fall back to the
deterministic `default_random_u64()` counter.

### 2026-12-30, IS-haea

Established a three-tier hybrid hashing invariant against algorithmic-complexity HashDoS while
preserving `ADR-0011` simulation determinism and zero new dependencies:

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

### 2026-12-30, IS-8rwr

Hardened `pgwire` `BACKUP TO` against authorization drift, filesystem TOCTOU symlink escapes, and
unbounded execution:

1. **Dual-gate authorization:** `BACKUP TO` over `pgwire` requires both `--allow-maintenance`
   (`check_maintenance_allowed`, SQLSTATE `42501`) and `--backup-root` (SQLSTATE `0A000`).
2. **Symlink-free Unix destination confinement:** Replaced `resolve_backup_dest` and post-creation
   `canonicalize` in `control.rs` (removing it from `DISALLOWED_ALLOW_FILES`) with
   `StdVfs::open_confined_backup_dir` inside `rizzdb-log`'s single `Vfs` seam (`ADR-0011`, zero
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

### 2026-12-30, IS-c6yr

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

### 2026-12-30, IS-3vn1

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

### 2026-12-30, IS-csc3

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
