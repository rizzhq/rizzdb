---
id: ADR-0050
title: "Minimal runtime dependency surface and optional TLS feature"
status: accepted
created: 2026-12-08
issues: [IS-bkrf, IS-92d3, IS-sybs, IS-n7qq, IS-1xwh]
---

# ADR-0050 — Minimal runtime dependency surface and optional TLS feature

## Context

The workspace dependency audit (`IS-4kap`, `docs/reviews/dependency-audit-2026-12.md`) found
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
  consumers (`rizzdb-otel`, `rizzdb-bench`, `rizzdb-demo-shop`) that do not expose the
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
   `rustls-pki-types`, `proc-macro2`) in root `[workspace.dependencies]`. `rizzdb-otel`
   integration tests use a minimal `TcpStream` HTTP/1.1 helper instead of `ureq`; `ureq`
   remains only in `rizzdb-demo-shop` while Cloud Run actively exports OTLP spans to GCP
   Cloud Trace (`deploy-demo.yml`).

## Alternatives considered

- **Disabling `std` on `crc-fast`:** Inspecting `crc-fast 1.10.0` showed `not(feature = "std")`
  switches CPU detection from runtime `is_x86_feature_detected!` / `is_aarch64_feature_detected!`
  to compile-time `cfg!(target_feature = ...)`, silently falling back to slow software tables on
  generic builds. Keeping `features = ["std"]` preserves full hardware SIMD speed.
- **Replacing `ring` / `rustls` or `ureq` in `rizzdb-demo-shop`:** Hand-rolling TLS or an HTTPS
  client is out of scope, and `deploy-demo.yml` currently exports OTLP traces to
  `https://telemetry.googleapis.com`.
- **In-house `SimVfs` ChaCha8 vs `xoshiro256++`:** `xoshiro256++` is ~55 lines of safe Rust,
  fast, passes BigCrush, and needed only three pinned crash-loop seeds re-pinned.

## Consequences

- Normal Linux builds compile zero proc-macro crates (`syn`, `thiserror-impl`, `borsh-derive`,
  etc. are absent from non-loom builds).
- Locked external crates drop from 130 to 102 and duplicate crate versions from 6 to 3
  (`rand`, `rand_core`, `r-efi` duplicates eliminated; `getrandom` reduced from 3 versions to 2).
- `rizzdb-otel` and `rizzdb-bench` (measurement build) no longer link `rustls`/`ring` or
  `proptest`/`rizzdb-model`.

## Amendments

### 2026-12-09, IS-92d3

Put `rizzdb-events` behind a default-on `events` Cargo feature on `rizzdb` (`default = ["tls",
"events"]`, gating `rizzdb::events`, `Database::events`, and `Database::events_lazy`). SQL-only
embedded consumers using `rizzdb` with `default-features = false` now skip compiling
`rizzdb-events` alongside `rustls`/`ring`.

### 2026-12-11, IS-sybs

Removed `rizzdb-events` and the `events` Cargo feature from `crates/rizzdb` entirely and moved
`rizzdb-events`, `rizzdb-otel`, and `rizzdb-http` into the standalone `experimental/` workspace.
Both `rizzdb` and `rizzdb-server` now compile with zero experimental or HTTP transport
dependencies in their default configuration.

### 2026-12-30, IS-n7qq

Added `jiff-tzdb` (`1.0`, `#![no_std]`, zero proc-macros, zero transitive dependencies) to
`rizzdb-core` as a pure static IANA TZif data table so `SET TIME ZONE` and `AT TIME ZONE` work
deterministically across `#![no_std]`, `SimVfs`, and `FROM scratch` static containers without
reading host `/usr/share/zoneinfo` or adding a heavyweight datetime library (`ADR-0128`).

### 2026-12-30, IS-1xwh

Added `getrandom = "0.4"` directly to `rizzdb-log` (already locked at `0.4.3` in `Cargo.lock` —
zero new locked crates and zero proc-macros) to replace the non-CSPRNG `RandomState::new().hash_one`
counter in `StdVfs::random_u64` and back `SimVfs::new_ephemeral()` (`Database::in_memory_with`)
with OS CSPRNG entropy (`os_random_u64`). `SimVfs::new(seed)` remains strictly deterministic.
