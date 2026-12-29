---
id: ADR-0124
title: "Typed Copy error enums on low-level storage and wire decode boundaries"
status: accepted
created: 2026-12-29
issues: [IS-zc06, IS-ny2m]
---

# ADR-0124 — Typed Copy error enums on low-level storage and wire decode boundaries

## Context

Low-level binary, block, manifest, WAL, and wire decoders across `rizzdb-lsm` (~106 sites) and
`rizzdb-log` (~49 sites plus `codec::DecodeResult<T> = Result<T, String>`) historically returned
`Result<T, String>` via `format!(...)`. That caused three recurring problems:

1. **Heap allocation on untrusted error paths:** corrupt disk blocks, fuzzed inputs, or malformed
   network frames allocate formatted `String`s inside inner decode loops instead of failing in
   O(1) stack space.
2. **Untyped failure classification:** callers (recovery, `verify`, block readers, manifest replay)
   cannot distinguish truncation, version mismatch, budget exhaustion, or structural corruption
   without string matching.
3. **Formal verification (Kani / CBMC) blowups:** formatting integer fields into `String` pulls
   `core::fmt::num` (64-bit decimal division) into CBMC, turning millisecond proofs into timeouts
   (`ADR-0118`).

Meanwhile, newer decode boundaries (`BloomDecodeError` in `rizzdb-wire`, `Lz4DecodeError` in
`rizzdb-lsm`) and public APIs (`rizzdb_core::Error`) already use typed enums, creating an
inconsistent pattern for contributors and future agents.

## Decision

Adopt a three-tier error boundary across the workspace:

1. **Low-level storage and wire decoders (`rizzdb-lsm`, `rizzdb-log`, `rizzdb-wire`,
   `rizzdb-server/src/wire`, and `Column::try_push` in `rizzdb-core`) MUST return `Copy`
   zero-allocation typed error enums/structs** (`#[derive(Clone, Copy, Debug, PartialEq, Eq)]`
   implementing `core::fmt::Display` and `core::error::Error`):
   - `rizzdb-core`: `ColumnTypeMismatch` (`Column::try_push`).
   - `rizzdb-wire`: `BloomDecodeError` (existing).
   - `rizzdb-log`: `Copy` `CodecError` (`codec::DecodeResult<T> = Result<T, CodecError>`),
     `Copy` `ManifestError`, and `Copy` `EditDecodeError` on binary/wire/manifest boundaries, plus
     typed `ReplayValidationError` on semantic catalog/WAL-replay validation (preserving rich
     table/key diagnostics while eliminating `Result<_, String>` across the entire crate).
   - `rizzdb-lsm`: `Lz4DecodeError`, `FsstDecodeError`, `ForDecodeError`, `TsDecodeError`,
     `ColumnDecodeError`, and `BlockDecodeError`.
   - `Copy` decoder variants carry only `Copy` metadata (`u8`/`u16`/`u32`/`u64`/`usize`, IDs,
     `DataType`, `&'static str`); human-readable formatting happens lazily in `Display` when
     converted to `rizzdb_core::Error::{StorageCorrupted, WalCorrupted, CheckpointCorrupted,
     UnsupportedFormat}` at the storage boundary.
2. **Public engine / SQL / server APIs keep `rizzdb_core::Error`** (typed enum variants carrying
   `String` diagnostic messages where rich query/schema context helps users).
3. **Test/oracle assertion helpers, CLI parsers, and benchmarks** (`#[cfg(test)]`,
   `#[cfg(feature = "testing")]`, `rizzdb-bench`, CLI `src/bin/`) may continue using
   `Result<_, String>`.
4. **Enforced by `cargo xtask check-disallowed`:** production code in `rizzdb-lsm/src/`,
   `rizzdb-log/src/`, `rizzdb-wire/src/`, and `rizzdb-server/src/wire/` is checked for
   `Result<..., String>` (with unit fixtures), preventing regressions by future agents.

## Alternatives considered

- **Keep `Result<_, String>` and add `*_typed` mirrors only for Kani:** duplicates decoder
  entrypoints and leaves runtime corruption paths heap-allocating.
- **Replace `String` inside `rizzdb_core::Error` globally:** high churn with little benefit for
  high-level SQL/DDL/CLI diagnostics that are rendered directly to users and PG wire error fields.

## Consequences

- Zero heap allocations on all low-level storage and wire decode error paths; Kani harnesses call
  production decoders directly without `*_typed` shims.
- Future agents adding or modifying decoders in `rizzdb-lsm`, `rizzdb-log`, `rizzdb-wire`, or
  `rizzdb-server/src/wire` receive an immediate `cargo xtask check-disallowed` failure if they
  introduce `Result<_, String>`.
- Error-message formatting lives in `Display` impls on the typed enums; adding a new decode error
  condition adds a `Copy` variant rather than an ad-hoc `format!`.

## References

- `n/a` (internal workspace error-boundary standardization building on `ADR-0117` and `ADR-0118`).

## Amendments

### 2026-12-29, IS-ny2m

Expanded the `result_string_errors` rule in `cargo xtask check-disallowed` from the four low-level
storage/wire crates to **all production library code across the workspace** (`crates/*/src/`,
excluding `rizzdb-bench`, `demo/shop`, CLI `src/bin/`, `testing.rs`/`testing/`, and
`#[cfg(test)]`/`#[cfg(kani)]`/`#[cfg(feature = "testing")]` items). Replaced the last five
production `Result<_, String>` helpers (`rizzdb_core::result::TypeAgreementError`,
`rizzdb_query::sql::agreement::AgreementError`, and `rizzdb_seg::recovery::SegmentMonotonicityError`)
so zero production library modules return `Result<_, String>`.

