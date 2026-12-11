---
id: ISS-d3zt
title: "Harden demo admin API auth/bounds and rizzdb-server security (SCRAM-SHA-256, cancel key, default limits)"
status: done
priority: P0
milestone: MS-0021
depends: []
created: 2026-12-11
adrs: [ADR-0055]
closed: 2026-12-11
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

## Outcome

- **Public demo admin API & SQL playground (`crates/rizzdb-demo-shop`, `crates/rizzdb`):**
  - Gated all admin mutation endpoints (`PATCH /api/products/:id`, `PATCH /api/customers/:id`,
    `POST /api/orders/:id/transition`, `POST /api/inventory/adjust`, `POST /api/shipments/:id/status`,
    `POST /api/reviews/:id/moderate`, and `POST /api/otel/retention`) behind fail-closed
    `RIZZDB_ADMIN_TOKEN` authorization (`X-Admin-Token` or `Authorization: Bearer`) with
    full-length constant-time comparison (`max(a.len(), b.len())`), plus `DemoHttpServer::bind_with_options`
    for explicit token injection in tests.
  - Added strict per-field length bounds across admin mutations, rejected unsafe `page_path` values
    (blocking `javascript:`, `data:`, `//`, external URLs, quotes, and control chars) on
    `POST /api/events/track`, and sanitized stored `page_path` reads in `admin/dashboard.rs` and
    `admin/users.rs`.
  - Added `Database::execute_with_timeout` in `crates/rizzdb/src/lib.rs` and enforced a 5-second
    timeout + 16 KiB query length cap in `ShopApp::run_readonly_sql` (returning HTTP `408` on
    cancellation).
- **`rizzdb-server` security & safe default limits (`crates/rizzdb-server`, `ADR-0055`):**
  - Added pure-Rust RFC 5802 / RFC 7677 `SCRAM-SHA-256` authentication (`AuthMethod::ScramSha256`
    default, `AuthMethod::Cleartext` opt-in, `--auth-method scram|cleartext` CLI flag) with OS
    CSPRNG salts/nonces, verified against the RFC 7677 vector and wire integration tests, plus
    updated the committed `pgwire` fuzz seed corpus (`pgwire_scram_sha256`).
  - Replaced predictable cancel keys with OS CSPRNG non-zero keys verified in constant time, and
    ignored plaintext `CancelRequest` packets when `require_tls` is enabled.
  - Set safe non-zero defaults in `ServerConfig::default()` (`max_connections = 128`,
    `statement_timeout = 30s`, `query_memory_limit = 256 MiB`), preserved them in the
    `rizzdb-server` CLI (with `--query-memory-limit-mb`), and added a loud `stderr` warning when
    binding non-loopback without auth.
- **Verification:** `scripts/check-closeout.py --fast`, `cargo check -p rizzdb-server --no-default-features --all-targets`, and `scripts/records.py check`.
