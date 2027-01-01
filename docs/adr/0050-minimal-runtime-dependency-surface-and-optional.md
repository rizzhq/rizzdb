# ADR-0050 — Minimal runtime dependency surface and optional TLS feature

- **Status:** accepted
- **Created:** 2026-12-08
- **Related:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0110](0110-event-driven-server-runtime-pre-auth.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md), [ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)

## Context

A workspace dependency audit found
130 locked external crates (6 duplicate versions) accounting for 60.6 % of clean debug unit-s.
Several runtime dependencies crossed crate boundaries unnecessarily:

- `thiserror` was the sole proc-macro dependency compiled in normal builds, used only for
  format-string `Display` on `rizzdb_core::Error` (zero `#[from]` / `#[source]`).
- Two CRC-32C crates (`crc32c` and `crc-fast`) coexisted across `rizzdb-log`, `rizzdb-index`,
  `rizzdb-lsm`, and `rizzdb-txn`.
- `rizzdb-log` pulled `rand` / `rand_chacha` 0.9 into every production binary for one
  `StdVfs::random_u64` call and `SimVfs`'s fault simulator, duplicating `rand` 0.10 from
  `proptest`.
- `rizzdb` unconditionally compiled `rustls` + `ring` + `rustls-webpki`, even for embedded
  consumers (such as embedded applications and benchmark binaries) that do not expose the
  PostgreSQL wire server with TLS.
- `rizzdb-bench` depended on `rizzdb-model` (and transitively `proptest`) solely for a
  one-column `KeyRange::from_values` helper.

## Decision

1. **Optional `tls` feature on `rizzdb`:** `rustls` and `rustls-pki-types` are optional
   dependencies behind `tls = ["dep:rustls", "dep:rustls-pki-types"]`, enabled by default
   (`default = ["tls"]`) so `rizzdb-server` and default callers keep TLS. Embedded consumers
   that do not serve PostgreSQL-wire TLS opt out via `rizzdb = { workspace = true,
   default-features = false }`. `ServerConfig` and `TlsConfig` remain part of the public API
   in both configurations; `Server::start` returns `Error::Unsupported` if `config.tls` is
   set when `tls` is disabled.
2. **Single CRC-32C boundary in `rizzdb-log`:** `rizzdb-log` exposes `crc32c` and
   `crc32c_append` backed by `crc-fast` (retaining `features = ["std"]` so runtime CPU SIMD
   feature detection stays active on generic builds). `crc32c` is removed from the workspace,
   and `rizzdb-index`, `rizzdb-lsm`, and `rizzdb-txn` use `rizzdb-log` with no direct CRC
   dependency (narrowing `INDEX_OUT` in `tools/xtask/src/lint.rs`).
3. **Zero proc-macros and zero runtime RNG crates in core storage:** `rizzdb-core` implements
   `Display` and `std::error::Error` manually (removing `thiserror`). `rizzdb-log` uses
   `std::collections::hash_map::RandomState` + `AtomicU64` in `StdVfs::random_u64` and a
   self-contained `xoshiro256++` PRNG in `SimVfs`, moving `rand` / `rand_chacha` (upgraded to
   0.10 to deduplicate with `proptest`) to `[dev-dependencies]`. `proptest` disables default
   features (`features = ["std"]`), and `rizzdb-bench` drops `rizzdb-model` from runtime
   dependencies.
4. **Workspace manifest hygiene:** All workspace crates inherit `version.workspace = true`
   (`0.1.0`) and centralize third-party versions (`stats_alloc`, `tempfile`, `rustls`,
   `rustls-pki-types`, `proc-macro2`) in root `[workspace.dependencies]`. HTTP integration
   tests use a minimal `TcpStream` HTTP/1.1 helper instead of pulling in an HTTP client crate.

## Alternatives considered

- **Disabling `std` on `crc-fast`:** Inspecting `crc-fast 1.10.0` showed `not(feature = "std")`
  switches CPU detection from runtime `is_x86_feature_detected!` / `is_aarch64_feature_detected!`
  to compile-time `cfg!(target_feature = ...)`, silently falling back to slow software tables on
  generic builds. Keeping `features = ["std"]` preserves full hardware SIMD speed.
- **Replacing `ring` / `rustls` for TLS:** Hand-rolling TLS is out of scope; gating TLS behind
  a Cargo feature keeps non-TLS builds minimal without risking custom cryptography.
- **In-house `SimVfs` ChaCha8 vs `xoshiro256++`:** `xoshiro256++` is ~55 lines of safe Rust,
  fast, passes BigCrush, and needed only three pinned crash-loop seeds re-pinned.

## Consequences

- Normal Linux builds compile zero proc-macro crates (`syn`, `thiserror-impl`, `borsh-derive`,
  etc. are absent from non-loom builds).
- Locked external crates drop from 130 to 102 and duplicate crate versions from 6 to 3
  (`rand`, `rand_core`, `r-efi` duplicates eliminated; `getrandom` reduced from 3 versions to 2).
- Non-TLS consumers and `rizzdb-bench` (measurement build) no longer link `rustls`/`ring` or
  `proptest`/`rizzdb-model`.

*Current specification:* [Crates, Errors & Static Gates](../internals/crates-and-errors.md).
