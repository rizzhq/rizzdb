---
id: ISS-ngyx
title: "Hardened SCRAM-SHA-256-PLUS, pre-derived verifiers, metered wire frames, and timed Parse/Describe"
status: done
priority: P1
milestone: MS-0024
depends: [ISS-r141]
created: 2026-12-23
adrs: [ADR-0111]
closed: 2026-12-24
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

## Behavior

- `Server::start` pre-derives `ScramVerifier` once and caches the leaf TLS cert SHA-256 hash.
- Over TLS, `AuthenticationSASL` advertises `SCRAM-SHA-256-PLUS` and `SCRAM-SHA-256`; GS2 `y`
  downgrade over TLS is rejected; wrong `c=` channel-binding data is rejected.
- Unknown usernames receive a deterministic per-(username, server-instance) mock salt and complete
  the full SCRAM exchange before failing with `28P01`.
- `StoredPortal` holds an RAII `MemoryReservation` for decoded `Bind` parameters against the
  shared `QueryMemoryPool`, and `Parse`/`Describe` enforce `statement_timeout` (`57014`).

## Tests

- Unit tests in `scram.rs`: RFC 7677 vector with pre-derived `ScramVerifier`, `SCRAM-SHA-256-PLUS`
  valid & mismatched `tls-server-end-point` channel binding, GS2 `y` downgrade rejection over TLS,
  and deterministic `mock_salt` for unknown users.
- Over-the-wire integration tests: TLS `SCRAM-SHA-256-PLUS` login, GS2 `y` downgrade rejection,
  unknown-user deterministic salt anti-enumeration, and `Bind` parameter `QueryMemoryPool`
  exhaustion (`53200`) + `Parse`/`Describe` timeout enforcement (`57014`).

## Outcome

- Pre-derived `ScramVerifier` (`salt`, `iterations`, `StoredKey`, `ServerKey`, instance-scoped
  `mock_salt_key`) once at `Server::start` (`ADR-0111`), removing per-login PBKDF2 work and
  deriving deterministic per-(username, server-instance) mock salts so unknown users run the full
  SCRAM exchange before failing with `28P01`.
- Implemented RFC 5929 `tls-server-end-point` channel binding (`SCRAM-SHA-256-PLUS` advertised
  alongside `SCRAM-SHA-256` over TLS), strict `c=` verification, and GS2 `y` downgrade rejection
  over TLS.
- Added `try_read_message_metered` (`WireFrame`) reserving frames >= 64 KiB from `QueryMemoryPool`
  before heap allocation, draining oversized frames into an 8 KiB stack scratch buffer on OOM for
  recoverable `53200` errors, and transferring the reservation cleanly into `handle_bind` without
  double-charging.
- Added `statement_timeout` (`57014`) enforcement to `handle_parse` and `describe_statement_with_params`.
- Verified with 3 unit tests in `scram.rs`, 3 new tests in `runtime_ops.rs`, over-the-wire TLS
  `SCRAM-SHA-256-PLUS` + GS2 `y` downgrade assertions in `pgwire_extended.rs`, and full
  `scripts/check-closeout.py --pre-push`.

