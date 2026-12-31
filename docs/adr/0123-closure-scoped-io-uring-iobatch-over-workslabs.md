# ADR-0123 — Closure-scoped io_uring IoBatch over WorkSlabs

- **Status:** accepted
- **Created:** 2026-12-29
- **Amends:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0028](0028-counting-allocator-for-rizzdb-memory.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)
- **Related:** [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md), [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)

## Context

`StdVfs`'s `ReadPool` fans out multi-block / multi-file reads across a 16-thread `pread` worker
pool, allocating a fresh `Vec<u8>` per read and paying thread wake-up + context-switch overhead on
every wave. Linux `io_uring` supports batched multi-file asynchronous reads directly into
pre-reserved `WorkSlab`s ([ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)), but completion-based kernel I/O requires strict lifetime,
cancellation, retry, EOF-disambiguation, and FD-close invariants to prevent kernel DMA use-after-free.

## Decision

1. **Closure-scoped `IoBatch` API (`crates/rizzdb-log/src/vfs/batch.rs` + `VfsReadFile::read_batch_unordered`):**
   - `VfsReadFile::read_batch_unordered(&self, ops: &mut [IoReadSlot<'_>], on_complete: &mut dyn FnMut(usize, Result<usize>) -> ControlFlow<()>) -> Result<IoBatchSummary>`
     executes multi-file reads into caller-borrowed buffers (`&mut [u8]`) and delivers completions
     out of order as they arrive.
   - `read_batch_into_slabs(...)` packs request slices into caller-owned `WorkSlab`s with zero
     per-read `Vec<u8>` heap allocations (chunking into waves if total bytes exceed slab capacity,
     and falling back to `read_at` for single spans larger than one slab).
   - Rust's borrow checker keeps every `VfsReadFile` and destination buffer pinned for the entire
     closure scope.
2. **Isolated Linux `io_uring` backend (`crates/rizzdb-log/src/vfs/io_uring.rs`, pure-Rust `io-uring = "0.7"`):**
   - Only file in `rizzdb-log` permitted `#![allow(unsafe_code)]` (amending [ADR-0028](0028-counting-allocator-for-rizzdb-memory.md) and
     `tools/xtask/src/lint/runner.rs`); `unsafe` is strictly confined to `sq.push` with `SAFETY:`
     invariants proved by the closure scope and RAII drain guard.
   - **Exact-flag capability probe + one-shot `pread` fallback:** probes
     `IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN` first, then basic `IoUring::new(128)`,
     permanently falling back to `pread` on `EPERM`/`ENOSYS`/`EMFILE`/non-Linux or re-entrant borrow.
   - **2-CQE cancel-and-drain RAII guard:** an active batch guard (`Drop`) guarantees that early
     `ControlFlow::Break(())` or a panic unwind issues `IORING_OP_ASYNC_CANCEL` for every in-flight
     read SQE and drains **both** every read CQE and every cancel CQE before returning or unwinding.
   - **Generation-tagged + poisoned `user_data`:** encodes `(cancel_bit, batch_gen, slot_gen, slot_idx)`
     with a non-zero `batch_gen` and poison sentinel (`0x5A5A_5A5A_5A5A_5A5A`), rejecting stale or
     corrupted CQEs.
   - **Two-phase bounded CQE drain & retries:** copies ready CQEs into a fixed stack buffer and
     advances the CQ head before invoking callbacks or resubmitting; retries `EINTR`/`EAGAIN`/`EBUSY`
     on submission and completion; resubmits partial short reads; disambiguates `res == 0` via
     synchronous `pread` (`read_into`); chunks batches larger than `MAX_IN_FLIGHT = 64` (half of
     `RING_ENTRIES = 128` to reserve SQ/CQ headroom for cancel SQEs); sets `IOSQE_ASYNC`
     conditionally on buffered batches (`remaining > 4 || len >= 32 KiB`).
   - **FD-close drain barrier:** `StdFile` carries an `FdDrainBarrier` (`AtomicUsize` + `Condvar`)
     entered before `sq.push` and exited only when the read CQE is reaped; `StdFile::drop` waits
     until `active == 0` before closing the OS descriptor.
3. **Deterministic `SimVfs` parity (`crates/rizzdb-log/src/sim/`):**
   - `SimVfs::set_batch_faults(SimBatchFaults)` deterministically injects reordered completions,
     short reads, `EAGAIN`/`EINTR` retries, and mid-batch `ControlFlow::Break(())` cancellation
     using `SimVfs`'s seeded RNG.
   - `IoBatch` is enrolled in `crates/rizzdb-log/tests/suite/vfs_contract.rs` across all `Vfs`
     implementations and forwarded through `CheckedReadFile` and `ReadOnlyOverlayVfs`.

## Alternatives considered

- **Async `Future` / Tokio-style `io_uring` ownership transfer:** requires moving owned buffers
  into every SQE and leaks cancellation safety if a `Future` is dropped without polling to
  completion; closure-scoped `submit_and_drain_unordered` with an RAII `Drop` cancel-and-drain
  barrier makes UAF structurally impossible.
- **`O_DIRECT` everywhere:** imposes 4 KiB read amplification on unaligned LZ4 `.run` blocks; buffered
  `io_uring` with conditional `IOSQE_ASYNC` delivers full throughput without alignment amplification.

## Consequences

- Multi-file batch reads run with zero per-read heap allocations on `WorkSlab`s on Linux while
  falling back transparently on macOS, containers without `io_uring`, or simulated VFS runs.
- `crates/rizzdb-log/src/vfs/io_uring.rs` becomes the second and only other audited
  `allow(unsafe_code)` file in the workspace alongside `crates/rizzdb-core/src/memory/alloc.rs`.
