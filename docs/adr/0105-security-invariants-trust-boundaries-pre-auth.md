# ADR-0105 — Security invariants: trust boundaries, pre-auth isolation, and cache/quoting safety

- **Status:** accepted
- **Created:** 2026-12-23
- **Related:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0110](0110-event-driven-server-runtime-pre-auth.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md)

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

RizzDB's workspace-wide `#![deny(unsafe_code)]` ([Memory & I/O](../internals/memory-and-io.md)) and release `overflow-checks = true`
eliminate the C memory-corruption-to-RCE escalation path, but the underlying logical, cache-drift,
DoS, quoting, and trust-boundary defect classes still apply as silent wrong results, panics, or
availability/isolation failures.

## Decision

Codify five architectural security invariants enforced across core subsystems and future server,
replication, RBAC, and extension work:

1. **Version-gated caches, never caller-driven invalidation:** Every cached SQL plan, write
   template, prepared-statement memo, and view expansion validates `(engine_id, CatalogVersion)`
   (plus `ColumnId` / schema metadata where applicable) at a single execution entry gate
   ([Query Execution](../internals/query-execution.md)), rather than relying on every DDL path to manually invalidate caches. Stateful SQL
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
5. **Adversarial trust-boundary audits:** Every major change that introduces or rewrites a trust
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

*Current specification:* [Server & Security](../internals/server-and-security.md).
