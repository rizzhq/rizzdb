# ADR-0111 — Pre-derived SCRAM-SHA-256-PLUS verifiers, anti-enumeration mock salts, and metered Bind/Parse

- **Status:** accepted
- **Created:** 2026-12-23
- **Amends:** [ADR-0055](0055-server-scram-sha-256-auth-and-safe-default.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md), [ADR-0100](0100-atomic-pgwire-framing-poison-on-partial-write.md)
- **Related:** [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0110](0110-event-driven-server-runtime-pre-auth.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

## Context

`rizzdb-server` previously generated a fresh salt and ran 4096-iteration `PBKDF2-HMAC-SHA-256` on
the plaintext `AuthConfig::password` on every login attempt (a pre-auth CPU DoS vector that also
retained the plaintext password in runtime memory), lacked `SCRAM-SHA-256-PLUS` TLS channel binding
and GS2 downgrade protection, did not meter `Bind` parameter allocations against the shared
`QueryMemoryPool`, and did not enforce `statement_timeout` during `Parse` and `Describe`.

## Decision

1. **Pre-derived `ScramVerifier` at startup (per PostgreSQL SCRAM-SHA-256):**
   - `Server::start` derives `(salt, iterations=4096, StoredKey, ServerKey)` plus a 32-byte
     per-instance `mock_nonce` once at startup.
   - Login verification recovers `ClientKey = ClientProof XOR HMAC(StoredKey, AuthMessage)` and
     checks `SHA256(ClientKey) == StoredKey` in constant time — zero PBKDF2 work per login.
2. **Deterministic anti-enumeration `mock_scram_secret`:**
   - When the client username does not match `AuthConfig::user`, the server derives
     `mock_salt = SHA256(username || mock_nonce)[..16]`, marks the challenge `doomed = true`, and
     runs the complete SCRAM round-trip before failing with `28P01` so unknown users cannot be
     enumerated via differing salts or early aborts.
3. **RFC 5929 `tls-server-end-point` channel binding (`SCRAM-SHA-256-PLUS`):**
   - `TlsConfig::build_rustls` caches `SHA-256(leaf_cert_der)` on `ServerRuntime`.
   - Over TLS, `AuthenticationSASL` advertises `["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"]`.
     Selecting `SCRAM-SHA-256-PLUS` requires GS2 `p=tls-server-end-point` and verifies `c=`
     against `base64(gs2_header || cert_hash)`. Selecting `SCRAM-SHA-256` over TLS accepts GS2 `n`
     and rejects GS2 `y` (downgrade attack protection per RFC 5802 §6).
4. **Metered `Bind` params and timed `Parse`/`Describe`:**
   - `handle_bind` reserves decoded parameter bytes from the shared `QueryMemoryPool` and stores
     the RAII `MemoryReservation` on `StoredPortal` so concurrent connections share the global
     query memory budget.
   - `handle_parse` and `handle_describe` enforce `state.statement_timeout`, returning `57014`
     when the deadline is exceeded.

## Alternatives considered

- **Keep per-login PBKDF2 with rate limiting:** Still burns ~1–2 ms CPU per hostile login attempt
  and does not support `SCRAM-SHA-256-PLUS` channel binding.

## Consequences

- Login verification is O(1) HMAC/SHA-256 work, TLS clients negotiate `SCRAM-SHA-256-PLUS`
  automatically, and `Bind`/`Parse`/`Describe` obey the shared memory and timeout budgets.

## Amendments

### 2026-12-26

- Replaced `Option<AuthConfig>` on `ServerRuntime` with `Option<RuntimeAuth>`
  (`ScramSha256 { user, verifier } | Cleartext { user, password }`) so SCRAM runtime drops the
  plaintext password immediately after deriving `ScramVerifier` at startup.
- Removed `#[cfg(any(feature = "tls", test))]` from the RFC 5929 X.509 DER signature-algorithm
  parser (`der_read_tlv`, `x509_signature_algorithm_oid`, `tls_server_end_point_hash` in
  `crates/rizzdb-server/src/scram.rs`) so `pgwire_protocol` fuzzing always exercises X.509 DER
  parsing alongside `COPY` framing.
- Switched `handle_copy_to_stdout` (`crates/rizzdb-server/src/copy.rs`) to metered `TrackedBuf`
  buffers and eliminated the unmetered full-frame heap copy in `wire.rs::write_msg` for payloads
  `> 512` bytes ([ADR-0100](0100-atomic-pgwire-framing-poison-on-partial-write.md)).
