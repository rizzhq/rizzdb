---
id: ISS-ngyx
title: "Hardened SCRAM-SHA-256-PLUS, pre-derived verifiers, metered wire frames, and timed Parse/Describe"
status: planned
priority: P1
milestone: MS-0024
depends: [ISS-r141]
created: 2026-12-23
---

# ISS-ngyx — Hardened SCRAM-SHA-256-PLUS, pre-derived verifiers, metered wire frames, and timed Parse/Describe

## Goal

Harden `rizzdb-server` authentication and wire resource accounting grounded in
`refs/postgres/src/backend/libpq/auth-scram.c` and `refs/pgbouncer/src/scram.c`:

1. Pre-derive `(salt, iterations, StoredKey, ServerKey)` once at server startup so login attempts
   never run per-connection PBKDF2 (eliminating CPU DoS and plaintext password retention).
2. Derive a deterministic anti-enumeration `mock_scram_secret` (`SHA256(username || server_nonce)`)
   for unknown users so the full SCRAM exchange runs and fails identically without leaking user
   existence.
3. Implement RFC 5929 `tls-server-end-point` channel binding (`SCRAM-SHA-256-PLUS` advertised over
   TLS) with GS2 `y` downgrade rejection over TLS and strict `c=` verification.
4. Meter wire frames and `Bind` parameter allocations against `QueryMemoryPool`, and enforce
   `statement_timeout` during `Parse` and `Describe`.
