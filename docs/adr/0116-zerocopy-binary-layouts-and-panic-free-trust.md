# ADR-0116 — `zerocopy` packed binary layouts for storage and wire headers

- **Status:** accepted
- **Created:** 2026-12-27
- **Related:** [ADR-0014](0014-lsm-row-store.md), [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md), [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md), [ADR-0136](0136-panic-free-clippy-denials-on-untrusted-boundaries.md)

## Context

On-disk headers and footers (`.run`, `.seg`, WAL segments and frames), Bloom filter blocks, and
`pgwire` frames parse fixed-width binary records from untrusted disk or socket buffers. Manual byte
slicing duplicates offset arithmetic across formats, risks silent layout drift, and forces
per-cache-miss heap allocations when decoding Bloom blocks into `Box<[u64]>`.

## Decision

Declare fixed-size binary headers, footers, and zero-copy views as `#[repr(C, packed)]` structs
using `zerocopy` (`default-features = false, features = ["derive"]`) with explicit endian integer
types (`LeU32`/`LeU64` for storage, `BeI16`/`BeI32`/`BeI64`/`BeU32` for `pgwire`):

- Derive `FromBytes`, `KnownLayout`, `Immutable`, and `Unaligned` so parsing borrows directly from
  arbitrary byte slices with zero `unsafe` and zero heap allocation.
- Guard every wire struct with a compile-time `const _: () = assert!(size_of::<T>() == EXPECTED_LEN);`
  check (`.run`, `.seg`, WAL, and `BloomHeaderWire` / `BloomView<'a>`).

## Alternatives considered

- **Hand-written slice helpers (`u32_at`, `try_into().expect(...)`):** Duplicates byte offsets,
  hides size mismatches until runtime, and relies on code review for bounds safety.
- **`unsafe` pointer casts or `bytemuck`:** Pointer casts conflict with `#![deny(unsafe_code)]`,
  and `bytemuck` lacks unaligned packed endian integer wrappers for arbitrary byte offsets.

## Consequences

- Header/footer size mismatches fail at compile time, and Bloom probes (`BloomView::view` +
  `may_contain`) allocate `0 B` on the heap.
- Pure `#![no_std]` `zerocopy` wire types move cleanly into Tier-1 `rizzdb-wire`
  ([ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)) for `cargo-kani` formal
  verification ([ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md)).

*Current specification:* [Crates, Errors & Static Gates](../internals/crates-and-errors.md).
