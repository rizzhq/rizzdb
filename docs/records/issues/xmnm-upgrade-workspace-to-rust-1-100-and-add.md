---
id: IS-xmnm
title: "Upgrade workspace to Rust 1.100 and add ManagedAlloc, TrackedBuf, and TrackedVec"
status: done
priority: P1
milestone: MS-0047
depends: []
created: 2026-12-24
adrs: [ADR-0113, ADR-0028]
closed: 2026-12-25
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

## Behavior

- Workspace toolchain pins `rust-toolchain.toml` to `1.100.1` and sets `rust-version = "1.100"` in
  both root `Cargo.toml` and `experimental/Cargo.toml`.
- `crates/rizzdb-core/src/memory.rs` becomes `crates/rizzdb-core/src/memory/{mod.rs,alloc.rs}`,
  where `alloc.rs` is the **sole** `#![allow(unsafe_code)]` module in the repository (`ADR-0028`
  amended; `crates/rizzdb-bench/src/peak.rs` becomes a safe re-export of generic
  `rizzdb_core::memory::CountingAlloc<A = std::alloc::System>`).
- `AccountingAlloc` (`unsafe impl Allocator`, delegating to `std::alloc::Global`) tracks exact
  `layout.size()` deltas on `allocate`/`allocate_zeroed`/`grow`/`grow_zeroed`/`shrink`/`deallocate`
  with zero panics/unwinds; wrapped safely as `AccountingVec<T>` and `AccountingBuf`.
- Private `BoundedAlloc` (`unsafe impl Allocator`) supports both `(Arc<MemoryManager>, MemoryClass)`
  and `SharedResources` (`Query` backing), checking bounds before `Global` allocation and rolling
  back atomically if `Global` fails. Never exposed directly on raw `Vec<T, BoundedAlloc>`.
- Public `TrackedVec<T>` and `TrackedBuf` expose only fallible growth (`try_with_capacity`,
  `try_reserve`, `try_reserve_exact`, `try_push`, `try_extend_from_slice`, `try_resize` returning
  `Result<()>` with `Error::QueryCancelled` preserved ahead of `Error::MemoryBudgetExceeded`, plus
  `*_or_full` variants returning `Result<bool>` for spillable operators).
- `tools/xtask/src/lint/runner.rs::unsafe_code()` and `tools/xtask/src/health.rs` are updated to
  confine `unsafe` solely to `crates/rizzdb-core/src/memory/alloc.rs`.

## Tests

- Unit tests in `rizzdb-core::memory::alloc` covering exact capacity tracking across growth,
  `clear`, `shrink_to_fit`, `shrink_to`, and `Drop`, cap breach (`MemoryBudgetExceeded` and
  `*_or_full` -> `Ok(false)`), simulated OOM (`set_fail_allocations`), `SharedResources`
  cancellation priority over `MemoryBudgetExceeded`, `AccountingBuf`, and `CountingAlloc`.
- Loom concurrency test (`loom_tracked_buf_concurrent_cap_and_drop`) under `RUSTFLAGS="--cfg loom"`
  proving zero drift and bounded `peak_total`.
- Full workspace `--pre-push` gate on Rust `1.100.1`.

## Outcome

Delivered as specified (gate: local `scripts/check-closeout.py --pre-push` on Rust `1.100.1`,
fresh-agent safety review of `crates/rizzdb-core/src/memory/alloc.rs`, push `ci.yml` queued):

- Upgraded toolchain pin in `rust-toolchain.toml` to `1.100.1` and `rust-version = "1.100"` in
  root `Cargo.toml` and `experimental/Cargo.toml`; resolved 10 new Rust `1.100.1`
  `clippy::needless_range_loop` lints, moved `stats_alloc` to `dev-dependencies` in
  `rizzdb-bench`, removed two unused workspace deps in `experimental/Cargo.toml`, and annotated
  `OsRng` in `tests/fixtures/disallowed/src/main.rs` so all 27/27 disallowed checks pass.
- Split `crates/rizzdb-core/src/memory.rs` into `memory/{mod.rs,alloc.rs}` with one audited
  `#![allow(unsafe_code)]` module implementing `AccountingAlloc`, private `BoundedAlloc`, safe
  fallible-only `TrackedVec<T>` / `TrackedBuf`, `AccountingVec<T>` / `AccountingBuf`, and generic
  `CountingAlloc<A = std::alloc::System>`. Turned `crates/rizzdb-bench/src/peak.rs` into a safe
  re-export so `memory/alloc.rs` is the sole `unsafe` file in the repo (`ADR-0028` amended;
  `tools/xtask` allowlist and `health.rs` oracle paths updated).
- Fresh-agent safety review findings addressed before close: removed lock-acquiring cache reclaim
  from `Allocator` impls, wrapped `dyn Resources` callbacks in `catch_unwind` to prevent unwind
  UAF/double-free after `Global.shrink`/`deallocate`, made `TrackedVec::shrink_to`/`shrink_to_fit`
  100% abort-free, and hardened `CountingAlloc` (`cap_plus_one` for `Some(0)`, CAS cap disarm,
  shrinking `realloc` bypass, `shrank` before `dealloc`).
- Verified with 6 unit tests + `loom_tracked_buf_concurrent_cap_and_drop` under `RUSTFLAGS="--cfg loom"`.


