---
id: ISS-d3zt
title: "Harden demo admin API auth/bounds and rizzdb-server security (SCRAM-SHA-256, cancel key, default limits)"
status: planned
priority: P0
milestone: MS-0021
depends: []
created: 2026-12-11
---

# ISS-d3zt — Harden demo admin API auth/bounds and rizzdb-server security (SCRAM-SHA-256, cancel key, default limits)

## Goal

Reproduced P0 security/DoS findings from [2026-12-11-claude.md](../reviews/2026-12-11-claude.md)
(Finding 5 + Network surface section):

1. **Public demo admin API (minimal guard until `MS-0022` replaces the demo web tier):** require
   authentication (or disable writes on the public instance), enforce strict field length bounds +
   safe URL validation (block `javascript:` hrefs), and apply a statement timeout on the SQL
   playground.
2. **`rizzdb-server` security & resource bounds:**
   - generate cryptographically random per-connection cancel keys and require auth/matching key;
   - add PostgreSQL `SCRAM-SHA-256` authentication alongside optional TLS, and warn loudly when
     binding non-loopback without auth;
   - set safe non-zero defaults for `max_connections`, `query_memory_limit`, and
     `statement_timeout`.

Out of scope: `rizzdb-otel` and `rizzdb-http` were moved to `experimental/` in `ISS-sybs` and are
no longer part of the production server surface.
