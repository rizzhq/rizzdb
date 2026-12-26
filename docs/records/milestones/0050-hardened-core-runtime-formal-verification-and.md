---
id: MS-0050
title: "Hardened core runtime, formal verification, and physical slab memory"
status: planned
created: 2026-12-26
---

# MS-0050 — Hardened core runtime, formal verification, and physical slab memory

## Goal

Bring the proven correctness, verification, memory-architecture, and I/O primitives validated by
[`experimental/rizzlang/PROTOTYPE_PLAN.md`](../../../experimental/rizzlang/PROTOTYPE_PLAN.md) into
production RizzDB in two cohesive waves, closing the remaining panic-DoS, non-determinism,
allocation-coverage, and static-RAM-partitioning gaps without leaving safe Rust:

### Wave A — Correctness, Panic-Free Boundaries, Allocator-Backed Collections & Formal Verification

- **Panic-free trust boundaries & zero-copy binary layouts:** adopt `zerocopy` (`FromBytes`,
  `LeU32`/`LeU64`, compile-time `size_of` assertions) for `.run`/`.seg`/WAL headers, footers, and
  `BloomView` (0 B decode allocation), and enforce module-level
  `#![deny(clippy::indexing_slicing, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::arithmetic_side_effects)]`
  across untrusted wire, SQL parser, and disk-format decoder boundaries.
- **Deterministic & bounded-stack static guardrails:** ban OS-seeded `std::collections::HashMap` /
  `HashSet` default `RandomState` in deterministic engine crates (`clippy.toml`), enforce
  `#[deny(unused_must_use)]` + debug/DST drop-bombs on state-machine guards (`FailedFlush`,
  `FileLease`), introduce explicit `DepthBudget` + iterative `Drop` for recursive AST/JSON/eval
  paths backed by an `xtask` AST recursion check and `depth = 10_000` regression tests.
- **Close remaining collection-accounting gaps (`ADR-0113`):** add `TrackedString` (safe UTF-8
  newtype over `TrackedVec<u8>`), allocator-backed deterministic `TrackedHashMap` / `TrackedHashSet`
  (via `hashbrown` + `allocator-api2` bridge over `BoundedAlloc`/`AccountingAlloc`, or flat
  `TrackedVec`-backed tables on hot operators), slab/arena-backed ordered structures for memtables
  and write overlays, and `TrackedArc` where shared inline payloads require exact accounting.
- **Two-tier `#![no_std]` isolation (compiler-enforced determinism & zero-alloc wire core):**
  - *Tier 1 (pure `#![no_std]`, no `alloc`):* isolate pure binary wire/format/codec/Bloom/MVCC
    kernels so `rustc` guarantees 0 B heap allocation and 0 OS calls by construction (ideal input
    for `cargo-kani`).
  - *Tier 2 (`#![no_std]` + `alloc`):* convert `rizzdb-sql` and `rizzdb-core` first (and stage
    upward expansion once `TrackedHashMap` replaces `std::collections::HashMap` and OS locks/`StdVfs`
    sit behind `feature = "std"`), gated in CI by `cargo check --no-default-features` to ban
    ambient OS/libc access transitively and unlock `wasm32-unknown-unknown` builds (complementary
    to `MS-0048`'s static `musl` Linux server binaries).
- **Offline `cargo-kani` formal verification in nightly CI:** add targeted bit-precise CBMC proofs
  (MVCC snapshot visibility, unbounded `MemoryArbitrator` accounting induction, total panic-free
  wire/footer/Bloom decoding, Bloom zero-false-negatives, and WAL/manifest state transitions) to
  nightly verification.

### Wave B — Physical Slab Memory Arbitrator, `SizeClassSlabCache` & Scoped `io_uring`

- **Dynamic lock-free `MemoryArbitrator` & `SizeClassSlabCache`:** replace fixed `MemoryShares`
  static partitioning with a unified physical 128 KiB slab pool shared dynamically across
  `BlockCache`/`RowCache`, `WriteBuffer`, and `Query` `WorkSlab`s (targeting ~85–95% idle RAM
  utilization with sub-millisecond cache yield and zero OOM under hard `CountingAlloc` caps),
  using size-classed slabs (`4K/8K/16K/32K/64K` bitmapped slots + bounded `Large` tier) to
  eliminate compaction P99 spikes and cut allocation churn by >25×.
- **Scoped completion-based `io_uring` `IoBatch` (Linux):** provide an isolated, closure-scoped
  `submit_and_drain_unordered` batch reader over pre-reserved `WorkSlab`s (with unconditional
  cancel-and-drain safety and `pread` fallback on non-Linux/restricted kernels) for batched
  multi-file `.run` and `.seg` reads.

Exit criteria, protocol, and reference-engine study (`## References`) are completed with the user
before activation.

## References

- Experimental evidence & runnable prototypes:
  `experimental/rizzlang/PROTOTYPE_PLAN.md` and `experimental/rizzlang/slab-cache/`.
- At activation, study 2–3 engines in `refs/` (`docs/project/references.md`, e.g., TigerBeetle,
  DuckDB, Pebble/RocksDB, DataFusion) for physical slab arbitration, size-class eviction / large
  tier balancing, `io_uring` cancellation/drain invariants, and bounded-stack/panic-free decoding,
  and record verified `refs/<repo>/<path>` pointers here.
