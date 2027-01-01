# ADR-0117 — Two-tier no_std crate boundary for wire kernels and core/sql

- **Status:** accepted
- **Created:** 2026-12-27
- **Related:** [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md), [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md)

## Context

Binary storage decoders, Bloom filter probes, MVCC retention rules, and the SQL frontend should
never perform ambient OS syscalls, touch the filesystem, read wall clocks, or silently pull in
host-only dependencies. In addition, offline formal verification (`cargo-kani`, [ADR-0118](0118-offline-cargo-kani-formal-verification-scope-and.md)) scales
best over a minimal, zero-allocation, panic-free kernel crate decoupled from `std` I/O and
synchronization primitives.

## Decision

Enforce `rustc`'s `#![no_std]` boundary in two explicit tiers, verified on every push in CI
(`cargo check --no-default-features -p rizzdb-wire -p rizzdb-core -p rizzdb-sql` in
`scripts/check-closeout.py --pre-push` and `.github/workflows/ci.yml` `cfg-checks`):

1. **Tier 1 (`crates/rizzdb-wire` — pure `#![no_std]`, zero `alloc`, zero `std`):**
   - Owns the zero-copy `zerocopy` wire layouts and panic-free decoders for `.run` headers/footers,
     `.seg` headers/footers/block trailers, WAL segment/frame headers, `BloomView`/`probes_for`,
     and pure MVCC retention kernels (`should_keep_version`, `should_keep_compaction_version`).
   - Enforces crate-wide `#![deny(clippy::indexing_slicing, clippy::expect_used, clippy::panic,
     clippy::unreachable, clippy::arithmetic_side_effects)]` and depends solely on `zerocopy`
     (`default-features = false, features = ["derive"]`).
   - `rizzdb-log`, `rizzdb-lsm`, and `rizzdb-index` re-export and delegate to `rizzdb-wire`,
     supplying their hardware-accelerated `crc32c` callback at the boundary.
2. **Tier 2 (`crates/rizzdb-core` and `crates/rizzdb-sql` — `#![no_std]` + `alloc`):**
   - Both crates define `default = ["std"]` and `#![cfg_attr(not(feature = "std"), no_std)]` with
     `extern crate alloc;`.
   - Genuine OS/std-only surfaces (`profile.rs`, `CountingAlloc<System>`, `QueryAllocScope`,
     `OnceLock` hooks, `std::io::Write`, `std::panic::catch_unwind`, `std::thread::panicking`)
     are gated behind `#[cfg(feature = "std")]`.
   - Core IEEE-754 float helpers (`trunc`, `fract`, `floor`, `ceil`, `round_ties_even`, `pow10`)
     use pure bit/loop implementations under `not(feature = "std")` and `f64::*` under `std`.

## Alternatives considered

- **Single-tier `#![no_std]` + `alloc` inside `rizzdb-core` only:** Would allow binary decoders
  and MVCC kernels to allocate silently and would force `cargo-kani` to compile the much larger
  `rizzdb-core` graph for pure wire proofs.
- **Forcing `#![no_std]` on `rizzdb-log`/`rizzdb-txn`/`rizzdb-exec`:** Adds high friction around
  `Vfs`, `Mutex`, `loom`/`shuttle`, and `roaring` with minimal verification benefit since those
  layers already isolate I/O behind `Vfs` and `Clock`.

## Consequences

- `rustc` statically guarantees 0 B heap allocation, 0 OS syscalls, and panic-freedom in
  `rizzdb-wire`, and zero ambient OS/filesystem/clock access in `rizzdb-core` and `rizzdb-sql`
  under `--no-default-features`.
- Any future `std::` import in `rizzdb-core` or `rizzdb-sql` must be rewritten to `core::`/`alloc::`
  or explicitly justified behind `#[cfg(feature = "std")]`, enforced on every push (~3 s in
  `target/no_std`).

*Current specification:* [Crates, Errors & Static Gates](../internals/crates-and-errors.md).
