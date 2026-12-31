# ADR-0116 — Zerocopy binary layouts and panic-free trust boundaries

- **Status:** accepted
- **Created:** 2026-12-27
- **Amends:** [ADR-0014](0014-lsm-row-store.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)
- **Amended by:** [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)
- **Related:** [ADR-0028](0028-counting-allocator-for-rizzdb-memory.md), [ADR-0100](0100-atomic-pgwire-framing-poison-on-partial-write.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md)

## Context

On-disk storage headers/footers (`.run`, `.seg`, WAL segments and frames), Bloom filter blocks,
PostgreSQL wire frames (`pgwire`), and SQL lexer/parser cursors all process untrusted bytes from
disk or network sockets. Manual byte slicing (`buf[40..44]`, `.try_into().expect("4 bytes")`) and
unchecked integer arithmetic make panic-freedom depend on code review rather than the compiler,
and decoding Bloom filter blocks into heap `Box<[u64]>` allocates per cache miss.

## Decision

1. **Zero-copy wire structs (`zerocopy` 0.8, `default-features = false, features = ["derive"]`):**
   Fixed-size binary headers and footers on untrusted boundaries are declared as `#[repr(C, packed)]`
   structs deriving `FromBytes, KnownLayout, Immutable, Unaligned` with explicit endian integer types
   (`LeU32`/`LeU64` for storage, `BeI16`/`BeI32`/`BeI64`/`BeU32` for `pgwire`) and compile-time
   `const _: () = assert!(size_of::<T>() == EXPECTED_LEN);` checks:
   - `.run`: `RunHeaderWire` (32 B) and `RunFooterWire` (64 B) in `rizzdb_lsm::run::wire`.
   - Bloom filters: `BloomHeaderWire` (9 B) and zero-allocation `BloomView<'a>` (`&'a [LeU64]`)
     with deterministic fixed-point `probes(bits_per_key)` in `rizzdb_lsm::bloom`.
   - `.seg`: `SegHeaderWire` (8 B), `SegFooterWire` (48 B), and `SegBlockTrailerWire` (4 B) in
     `rizzdb_index::segment::wire`.
   - WAL: `WalSegmentHeaderWire` (28 B) and `WalFrameHeaderWire` (16 B) in `rizzdb_log::wal::wire`.
2. **Module-level panic-free trust-boundary lints:**
   All untrusted binary decoder modules (`run::wire`, `bloom::wire`, `segment::wire`, `wal::wire`,
   `rizzdb_server::wire::frame::decode`) and the SQL lexer/parser cursor boundary
   (`rizzdb_sql::lexer`, `rizzdb_sql::parser` cursor methods) enforce:
   `#[deny(clippy::indexing_slicing, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::arithmetic_side_effects)]`.
   All decoding must return structured errors (or `Option`/`SegmentClass::Invalid`) and never panic.
3. **Verification:**
   Every zero-copy decoder is fuzz-tested across 100k+ randomized/truncated buffers, and
   `BloomView::view` + `may_contain` is gated at `0 B` heap allocation under `QueryAllocScope`.

## Alternatives considered

- **Hand-written slice helpers (`u32_at`, `try_into().expect(...)`):** Duplicates offset math across
  formats, risks silent layout drift, and allows panics to creep back in under refactoring.
- **`unsafe` pointer casts / `bytemuck`:** Violates `unsafe_code = "deny"` ([ADR-0028](0028-counting-allocator-for-rizzdb-memory.md)) or lacks
  unaligned packed endian integer wrappers (`LeU32`/`LeU64`/`BeI32`) needed for zero-copy views
  over arbitrary byte buffers.

## Consequences

- Format layout mismatches fail at compile time via `const assert!(size_of::<T>() == ...)`.
- Adding a panicking index, `.expect(...)`, or unchecked arithmetic inside any guarded trust
  boundary fails `cargo clippy -- -D warnings`.
- Zero-copy `no_std`-compatible wire layouts directly enable Tier 1 `#![no_std]` isolation and
  `cargo-kani` formal verification of binary decoders in follow-up work.

## Amendments

### 2026-12-27 — [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)

Moves `.run`, `.seg`, WAL, and `BloomView` `zerocopy` wire layouts and decoders into pure `#![no_std]` (zero `alloc`) `crates/rizzdb-wire`.
