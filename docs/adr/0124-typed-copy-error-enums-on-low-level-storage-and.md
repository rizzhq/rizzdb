# ADR-0124 — Typed Copy error enums on low-level storage and wire decode boundaries

- **Status:** accepted
- **Created:** 2026-12-29
- **Amends:** [ADR-0036](0036-manifest-edit-log.md), [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md), [ADR-0084](0084-type-and-value-agreement-oracle-in-testing.md), [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md), [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md)
- **Amended by:** [ADR-0126](0126-compact-32-byte-error-layout-enum-generated.md)
- **Related:** [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md), [ADR-0125](0125-typed-queryerrorkind-cancelkind-and-single.md)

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
   ([ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md)).

Meanwhile, newer decode boundaries (`BloomDecodeError` in `rizzdb-wire`, `Lz4DecodeError` in
`rizzdb-lsm`) and public APIs (`rizzdb_core::Error`) already use typed enums, creating an
inconsistent pattern across the codebase.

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
   `Result<..., String>` (with unit fixtures), preventing future regressions.

## Alternatives considered

- **Keep `Result<_, String>` and add `*_typed` mirrors only for Kani:** duplicates decoder
  entrypoints and leaves runtime corruption paths heap-allocating.
- **Replace `String` inside `rizzdb_core::Error` globally:** high churn with little benefit for
  high-level SQL/DDL/CLI diagnostics that are rendered directly to users and PG wire error fields.

## Consequences

- Zero heap allocations on all low-level storage and wire decode error paths; Kani harnesses call
  production decoders directly without `*_typed` shims.
- Changes adding or modifying decoders in `rizzdb-lsm`, `rizzdb-log`, `rizzdb-wire`, or
  `rizzdb-server/src/wire` receive an immediate `cargo xtask check-disallowed` failure if they
  introduce `Result<_, String>`.
- Error-message formatting lives in `Display` impls on the typed enums; adding a new decode error
  condition adds a `Copy` variant rather than an ad-hoc `format!`.

## Amendments

### 2026-12-29

Expanded the `result_string_errors` rule in `cargo xtask check-disallowed` from the four low-level
storage/wire crates to **all production library code across the workspace** (`crates/*/src/`,
excluding `rizzdb-bench`, `demo/shop`, CLI `src/bin/`, `testing.rs`/`testing/`, and
`#[cfg(test)]`/`#[cfg(kani)]`/`#[cfg(feature = "testing")]` items). Replaced the last five
production `Result<_, String>` helpers (`rizzdb_core::result::TypeAgreementError`,
`rizzdb_query::sql::agreement::AgreementError`, and `rizzdb_seg::recovery::SegmentMonotonicityError`)
so zero production library modules return `Result<_, String>`.

### 2026-12-30 — [ADR-0126](0126-compact-32-byte-error-layout-enum-generated.md)

Enforces compile-time byte-size ceilings (`ManifestError <= 56 B`, `EditDecodeError <= 64 B`, `large-error-threshold = 65`) across typed error enums.
