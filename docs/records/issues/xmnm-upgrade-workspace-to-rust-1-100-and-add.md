---
id: IS-xmnm
title: "Upgrade workspace to Rust 1.100 and add ManagedAlloc, TrackedBuf, and TrackedVec"
status: planned
priority: P1
milestone: MS-0047
depends: []
created: 2026-12-24
adrs: [ADR-0113]
---

# IS-xmnm — Upgrade workspace to Rust 1.100 and add ManagedAlloc, TrackedBuf, and TrackedVec

## Goal

Upgrade the workspace toolchain from Rust `1.99.1` to `1.100.x` (leveraging the newly stabilized
`std::alloc::Allocator` trait for `Vec<T, A>` and `Box<T, A>`) and build the safe per-collection
memory-accounting primitives in `rizzdb-core` (`ADR-0113`):

1. **Toolchain upgrade:** bump `rust-toolchain.toml`, `Cargo.toml` (`rust-version`), and CI
   workflow pins to `1.100.x`, verifying all workspace crates, `loom`, `shuttle`, `clippy`, and
   `nextest` suites pass cleanly.
2. **One audited `unsafe impl Allocator` module in `rizzdb-core` (`memory/alloc.rs`):**
   - `AccountingAlloc` (backed by `Arc<MemoryManager>` or borrowed `&MemoryManager` +
     `MemoryClass`): delegates to `std::alloc::Global` and atomically tracks exact `layout.size()`
     deltas across `allocate`, `allocate_zeroed`, `grow`, `grow_zeroed`, `shrink`, and
     `deallocate` with zero unwinds. Used for eviction/backpressure classes (`Cache`,
     `WriteBuffer`) where infallible `Vec::push` must never abort.
   - Private `BoundedAlloc`: enforces `MemoryManager::try_claim_bounded` (and `Resources::try_reserve`
     variant for query operators) before delegating to `Global`, returning `Err(AllocError)` on
     cap breach with exact rollback if `Global` fails. Kept private to `memory/alloc.rs` so no
     caller can construct a raw `Vec<T, BoundedAlloc>` and accidentally abort via infallible
     `push`.
   - Amend `ADR-0028` and update `tools/xtask`'s `unsafe_code` allowlist to permit only this
     single audited module alongside `rizzdb-bench/src/peak.rs`.
3. **Safe fallible-only wrappers (`TrackedBuf` and `TrackedVec<T>`):**
   - Wrap `Vec<u8, BoundedAlloc>` and `Vec<T, BoundedAlloc>` (plus `AccountingBuf` for
     accounting-only classes) exposing only fallible growth (`try_with_capacity`, `try_reserve`,
     `try_reserve_exact`, `try_push`, `try_extend_from_slice`, `try_resize`) that return
     `Result<_, Error>` (`Error::MemoryBudgetExceeded`) or a spillable `bool` without ever
     calling `handle_alloc_error`.
   - Verify exact capacity accounting across growth, `shrink_to_fit`, `clear` + `drop`, simulated
     OOM (`set_fail_allocations`), and concurrent Loom schedules.
