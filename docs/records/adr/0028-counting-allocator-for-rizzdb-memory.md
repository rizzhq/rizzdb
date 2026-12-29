---
id: ADR-0028
title: "A counting allocator for `rizzdb-memory`"
status: accepted
created: 2026-11-16
note: "(Phase 22)"
issues: [IS-vtqh, IS-xmnm, IS-3pg2, IS-vg2m]
---

# ADR-0028 — A counting allocator for `rizzdb-memory`

- **Status:** Accepted (2026-11-16, code review of Phase 22 item 11; agent judgment under the
- **Audit (2026-11-26):** checked against the code and later ADRs: the Decision matches the code.
  P2 delegation)
- **Date:** 2026-11-16
- **Phase / spec:** [phase-22-keys-and-types](../archive/phases/phase-22-keys-and-types.md)
- **Related:** ADR-0011 (disallowed APIs); [development process](../development-process.md)
  ("No `unsafe` without an ADR")

## Context

`rizzdb-memory build-transient` (Phase 14 item 1) asserts that a handover build's transient
heap stays within a computed bound. It measures the transient as the peak of the live heap
during the build minus the heap once the build is attached. The live heap comes from
`stats_alloc` (allocated minus deallocated bytes); the peak comes from a thread that polls
it in a spin loop. Under CPU contention the polling thread is descheduled and misses peaks:
`handover_builds_stream_within_two_chunks` failed in a loaded DoD run because the smaller
build's peak was under-measured, so the transient appeared to grow with the row count. The
check therefore carries a slack of one scan chunk for the sampler, and it is still
load-sensitive.

An exact peak needs the allocator to keep it: on every allocation, the maximum of the live
bytes so far, resettable before each build. `stats_alloc` keeps no peak. A global allocator
is an `unsafe impl GlobalAlloc`, and the workspace forbids `unsafe` code without an ADR.

The other subcommands of the same binary (V4 memory, `larger-than-memory`,
`oversized-reopen`, `rep-bytes`, `--workload`) report live-heap figures that earlier phases
measured with `stats_alloc` over `System`; they must keep `System`'s behaviour (in-place
`realloc`, lazily zeroed `alloc_zeroed`) and the same accounting, so their figures stay
comparable.

## Decision

1. `crates/rizzdb-bench/src/peak.rs` defines `CountingAlloc`, a global allocator used only by
   the `rizzdb-memory` binary (`#[global_allocator]` in `src/bin/memory.rs`). It is the only
   `unsafe` code in the repository.
2. Every method delegates unchanged to `System`: `alloc`, `dealloc`, `alloc_zeroed` and
   `realloc` call the same `System` method with the same arguments and return its result.
   No header, no copy, no other allocation.
3. Counting, with relaxed atomics: a successful `alloc` or `alloc_zeroed` adds the layout's
   size to the live bytes (`fetch_add`) and raises the peak to the new total (`fetch_max`);
   `dealloc` subtracts it (`fetch_sub`); a successful `realloc` adds or subtracts the size
   difference, raising the peak when it grows. This is `stats_alloc`'s accounting (realloc
   growth and shrinkage), so `live()` reports what `stats_alloc` reported.
   `reset_peak()` sets the peak to the current live bytes; `peak()` reads it.
4. The workspace lint `unsafe_code` is `deny` instead of `forbid`, so that `peak.rs` alone can
   carry `#![allow(unsafe_code)]`; every `unsafe` block and the `unsafe impl` have a
   `SAFETY:` comment. `scripts/check-disallowed.sh` fails if the word `unsafe` or
   `allow(unsafe_code)` appears in any Rust file under `crates/` or `tests/` other than
   `peak.rs`.
5. `peak.rs` has a unit test of the counts (alloc, zeroed alloc, growing and shrinking
   realloc, dealloc, reset).
6. `build-transient` reads the build's peak from the allocator (reset before the build) and
   drops the sampler. Its flatness check keeps a slack of one chunk, now for the data: the
   exact peak still varies with where the scan chunks end relative to the builder's vector
   growth (an index build measured 25 KiB at 25 000 rows and 33 KiB at 100 000, against a
   bound that grows by 1 KiB).

## Alternatives considered

- **Keep the polling sampler:** load-sensitive by construction (a descheduled thread misses
  peaks); the slack it needs hides real growth of up to a chunk.
- **`peak_alloc` (used briefly in `fb3ce71`):** keeps a resettable peak, but its `realloc`
  always allocates, copies and frees, and its `alloc_zeroed` allocates and then writes zeros,
  for the whole binary: the other subcommands' figures would no longer be `System`'s.
- **`cap`:** wraps any allocator and delegates, but its peak (`max_allocated`, feature
  `stats`) has no reset and is not raised by `realloc` growth.
- **`allocation-counter`:** counts per thread inside a closure; a build that allocates on
  another thread, or a live-heap figure for the whole process, is out of reach.
- **`tracking-allocator`:** adds a header to every allocation (changing sizes and
  alignment) and leaves `realloc` to the default allocate-and-copy.
- **Forking a crate into the workspace:** the same `unsafe` code, with more of it.

## Consequences

- `build-transient` is exact, deterministic for a given row count and independent of load.
- The binary's other figures are unchanged: same `System` calls, same accounting as
  `stats_alloc`.
- The repository has one small `unsafe` module; any other `unsafe` fails
  `check-disallowed.sh`, and `deny` still rejects it at compile time without an explicit
  `allow`.
- `stats_alloc` stays for the allocation tests (`capture_bound.rs`, `block_charge.rs`,
  `sim_pages.rs`), which measure live bytes only.

## Amendments

### 2026-12-15, IS-vtqh

`CountingAlloc` also has an optional hard cap on the live bytes (`set_cap`): the first
allocation that would take them past it fails (returns null, so the process aborts with Rust's
allocation-failure message), and that failure removes the cap, so the abort's message and
backtrace can still allocate. A failed `realloc` leaves its block allocated, as its contract
requires. The resource oracle (ADR-0085) is its second user, as its test binary's global
allocator; `rizzdb-memory` never sets a cap, so its figures are unchanged. Still the only
`unsafe` code of the repository.

### 2026-12-25, IS-xmnm

Moved `CountingAlloc` (now generic `CountingAlloc<A = std::alloc::System>`) into
`crates/rizzdb-core/src/memory/alloc.rs` alongside the Rust `1.100.1` `std::alloc::Allocator`
implementations (`AccountingAlloc` and private `BoundedAlloc`, wrapped safely by `TrackedVec`,
`TrackedBuf`, `AccountingVec`, and `AccountingBuf`; `ADR-0113`). `crates/rizzdb-bench/src/peak.rs`
is now a safe re-export with zero `unsafe` code, so `crates/rizzdb-core/src/memory/alloc.rs` is the
**sole** `#![allow(unsafe_code)]` file in the repository (enforced by
`cargo xtask check-disallowed`). Every `unsafe` block and `unsafe impl` delegates unchanged to
`std::alloc::Global` or the wrapped `GlobalAlloc`, carries a `SAFETY:` comment, never unwinds, and
accounts exact `Layout::size()` deltas.

### 2026-12-28, IS-3pg2

Migrated the remaining five allocation tests (`sim_pages.rs`, `block_charge.rs`, `column_scan.rs`,
`chunked_memory_bound.rs`, and `capture_bound.rs`) onto `rizzdb_core::CountingAlloc` and
`QueryAllocScope`, and removed the `stats_alloc` dependency from workspace `Cargo.toml` and
`Cargo.lock`. All allocation-bound and drift-oracle suites now share the single exact live/peak/
realloc accounting implementation in `crates/rizzdb-core/src/memory/alloc.rs`.

### 2026-12-29, IS-vg2m

Expanded the audited `#![allow(unsafe_code)]` allowlist in `tools/xtask/src/lint/runner.rs` to
include a second isolated module: `crates/rizzdb-log/src/vfs/io_uring.rs` (Linux-only, pure-Rust
`io-uring = "0.7"`, `ADR-0123`). `unsafe` in that file is strictly confined to `io_uring` SQE
submission (`sq.push`) over caller-borrowed buffers pinned for the full closure scope, guarded by
an RAII 2-CQE cancel-and-drain barrier (including on early exit and unwind), generation-tagged +
poisoned `user_data`, and an `FdDrainBarrier` on `StdFile`. Every `unsafe` block carries a
`SAFETY:` comment; `cargo xtask check-disallowed` continues to forbid `unsafe` in all other files
under `crates/` and `tests/`.
