# RizzLang: Minimal Systems Language for OOM-Free Database Engines

## 1. Narrow Goal & Radical Simplicity

RizzLang is **not** a general-purpose programming language. It targets one narrow problem:
writing **storage engines, buffer/block caches, WAL/recovery, and vectorized query operators**
that achieve:

1. **High physical RAM utilization (90–95%) with zero OOM aborts:** No hidden global heap, no
   unbounded `Vec::push`, and physical slab sharing across cache, write buffers, and queries.
2. **Zero external fragmentation drift:** Cache and working memory live in fixed-size physical
   slabs (64–256 KiB, default 128 KiB) with byte-budgeted incremental compaction and slab-accounted
   metadata — so `resident_bytes()` equals physical allocated bytes.
3. **Zero ambient authority for deterministic simulation:** Engine code cannot call OS clocks,
   filesystems, threads, randomness, or `malloc` unless passed as a static capability.
4. **Total crash-freedom on untrusted SQL and corrupt disk pages:** No implicit panics, no
   unwinding across linear resources, no unbounded recursion, and explicit overflow semantics.
5. **Safe zero-copy binary formats:** Exact-size packed headers/footers with compile-time layout
   assertions and little-endian wrapper types (`le<T>`).

Everything that does not directly serve these five goals is **explicitly cut** (see §7).

---

## 2. The Safe Rust Core (Kept) & Removals

| Feature | Status | Rule |
| --- | --- | --- |
| Ownership, `&T` XOR `&mut T`, lifetimes, `Send`/`Sync` | **Kept** | Unchanged from Rust. |
| `struct`, `enum`, `trait`, generics, `Result`, `Option`, `const fn` | **Kept** | Unchanged from Rust. |
| Global allocator (`#[global_allocator]`, `Box`, `Vec`, `String`, `format!`) | **Removed** | Every heap collection takes an explicit pool/arena handle and grows fallibly (`Result<_, OutOfMemory>`). |
| Ambient OS stdlib (`std::fs`, `Instant::now`, `thread_local!`, `RandomState`) | **Removed** | Supplied via static monomorphic `with` capabilities. |
| Implicit panics & stack unwinding | **Removed** | `#![forbid(effect_panic)]` default; fatal invariant violations use `panic = abort` (never unwind). |
| Implicit integer overflow | **Removed** | Bare `+`/`-`/`*` require range proof; otherwise explicit `+%` (wrap), `+|` (saturate), `+?` (checked). |
| Unbounded recursion | **Removed** | `#![forbid(recursion)]` default; tree walks use explicit fuel loops + iterative `Drop`. |
| `unsafe` | **Isolated** | Confined strictly to the audited physical `SlabEngine` / FFI / `io_uring` runtime crate. |

---

## 3. Memory Architecture: 95% RAM, Zero OOM, Zero Deadlock

### 3.1 Physical Slab Engine (128 KiB Slabs + Large-Object Tier)

A single `SlabEngine` owns a fixed physical memory ceiling (`total_budget`), partitioned into
**128 KiB slabs** (configurable 64 KiB for tight 16 MiB embedded budgets, up to 256 KiB for large
servers — never 2 MiB-per-shard, which wastes 32 MiB before caching a single block):

- **Small & medium payloads (`<= SLAB_BYTES / 2`, e.g., 4 KiB LZ4 blocks, 16 KiB entries, small
  filters):** Packed into 128 KiB relocatable slabs with **slot indirection** (§3.2).
- **Large payloads (`> SLAB_BYTES / 2`, e.g., 64 MiB column row groups or large Bloom filters):**
  Allocated via an explicit **large-object tier** backed by the exact same `MemoryArbitrator` byte
  budget, rejected immediately up front if larger than the class ceiling (never evicting the entire
  cache before failing).
- **Metadata lives in the same budget:** Cache hash tables, LRU slot arrays, and indirection
  entries are allocated from the same `SlabEngine` class (`Cache`), so `resident_bytes()` includes
  100% of metadata and data — zero hidden drift.

### 3.2 Relocatable Cache Region with Slot Indirection (Zero Stale Handles)

A direct `(slab_id, offset, gen)` handle breaks the moment compaction moves an object. RizzLang's
relocatable region uses a **two-level handle**:

```text
CacheKey ──► HashMap ──► EntryId (index + generation)
                             │
                             ▼ (Indirection Table, 16 B / entry, slab-accounted)
                         (slab_id, offset, len, tag)
                             │
                             ▼ (128 KiB Physical Slab with atomic pin_count)
                         [ aligned payload bytes ]
```

- **O(1) Safe Relocation:** When `compact_step(max_copy_bytes)` moves a live object from a sparse
  unpinned slab `A` to a dense target slab `B`, it updates **only** `entries[entry_id]` under the
  shard lock. No external handle or key is invalidated.
- **No Pin Starvation:** Readers acquire a short-lived lexical `PinGuard` (or copy-out small blocks
  when holding data across async I/O — **no `into_owned_pin()` escape hatch**). During eviction,
  actively pinned entries are **skipped** (never `break`ing the eviction loop).
- **Byte-Budgeted Compaction:** Compaction copies at most `max_copy_bytes` (e.g., 256 KiB) per call,
  bounding worst-case P99 shard lock hold time to tens of microseconds.

### 3.3 Lock-Free Pull-Based `MemoryArbitrator` (Zero Deadlock)

A synchronous `MemoryArbitrator -> BlockCache::reclaim_slabs()` callback deadlocks if a thread
already holds a cache shard lock (or triggers I/O under lock). RizzLang forbids upward callbacks
from the arbitrator:

```mermaid
flowchart TB
    ARB["MemoryArbitrator (Lock-Free Atomics + Global Slab Free-List)"]
    ARB -->|"Lock-free atomic claim / return"| STAT["StaticPool (WAL, Locks, Emergency Reserve)"]
    ARB -->|"Lock-free atomic cache_target_slabs watermark"| CACHE["BlockCache Shards (Pull-evict & return slabs)"]
    ARB -->|"Reserve -> ChunkToken (64–128 KiB)"| WRK["Query / WriteBuffer / Compaction Arenas"]
    WRK -.->|"1. Lower cache_target_slabs\n2. Drain free-list or notify shrinker\n3. Cooperative spill() outside any lock"| ARB
```

1. `MemoryArbitrator` holds **only** lock-free atomic counters (`used_bytes`, `cache_target_bytes`,
   per-class watermarks) and a lock-free/leaf slab free-list. It **never** calls into `BlockCache`,
   operators, or `Vfs`.
2. When `Query` or `WriteBuffer` needs slabs and the free-list is low, it atomically lowers
   `cache_target_bytes`. Cache shards check `resident_bytes > shard_target` opportunistically (and a
   dedicated non-nested shrink step evicts & pushes freed 128 KiB slabs to the free-list **outside**
   any caller lock).
3. If slabs are still unavailable after bounded shrink, the query operator cooperatively spills to
   disk (outside allocator/cache locks) or returns `Err(OutOfMemory)`.

### 3.4 Four Simple Memory Patterns

| Pattern | Lifetime & Ownership | Use Case |
| --- | --- | --- |
| `StaticPool<T, N>` | Allocated once at startup; never fails with OS OOM | WAL rings, lock tables, emergency rollback/error buffers |
| `Arena` (hierarchical) | Scoped to query/txn; O(1) bulk slab return on drop | SQL planner, hash join/agg partitions, txn write overlay |
| `RelocatableRegion` | 128 KiB slabs + indirection table + byte-budgeted compaction | `BlockCache`, `RowCache`, immutable metadata/filters |
| `Reserve -> Spend` | Coarse `ChunkToken` (64–128 KiB) reserved once, bump-spent inside loop | Block encoding, flush/compaction writers, batch builders |

Every owned container (`PoolVec`, `PoolHashMap`, `SlabBuf`) stores a non-ambient `PoolId` / handle
reference so returning memory to the wrong engine instance in multi-DB processes or DST is
impossible.

---

## 4. Static Monomorphic Capabilities (`with`)

Capabilities are **strictly monomorphic implicit parameters** — never stored in `dyn Trait`, never
captured by escaping closures, and never invoked inside `Drop`:

```rust
pub fn flush_step(job: FlushJob) -> StepOutcome
    with io: Vfs, arb: MemoryArbitrator
```

- **Zero overhead:** Desugars directly to extra `&impl Vfs` / `&MemoryArbitrator` parameters.
- **No ambient authority:** Functions without `with io: Vfs` or `with clock: Clock` cannot perform
  I/O or read wall time. In DST, passing `SimVfs` + `SimClock` + `SimScheduler` at the entry point
  makes the entire engine execution deterministic by construction.
- **No hidden I/O smuggling:** Because `MemoryArbitrator` is strictly lock-free and never performs
  I/O, declaring `with arb: MemoryArbitrator` cannot smuggle disk writes into a read-only or
  commit-critical function.

---

## 5. Scoped Stack-Only Linear Guards & Typestate

Full general linear types break down inside generic containers (`Vec`, `Option`, `Iterator`, `for`),
closures (`.map_err`), `select!`, and unwinding. RizzLang keeps linearity **tiny and sound** with
three strict rules:

1. **Stack-only & `!Send`:** A `linear` value (`FileLease`, `IoBatch`, `FailedFlush`, `ChunkToken`)
   lives only in local variables or function arguments/returns. It **cannot** be placed inside
   `Vec`, `Option`, `Arc`, `Mutex`, `Iterator`, or capturing closures.
2. **Explicit control flow only:** No `?` or `break` while a `linear` local is live unless an
   explicit discharge arm runs (standard `match`, never `.map_err(|_| consume(lin))`).
3. **`panic = abort` (no unwinding):** Because engine code is `#![forbid(effect_panic)]` and fatal
   assertion failures abort immediately, unwinding can never skip discharging a linear DMA guard.

For batched `io_uring` I/O, the runtime provides one fixed-capacity primitive **`linear IoBatch<N>`**
whose `submit_read` borrows leased FDs strictly for the batch scope and whose `drain_all(self)`
reaps CQEs **out of order** (avoiding head-of-line blocking) and cancels-and-drains remaining ops
on early error/cancellation before returning buffers to `MemoryArbitrator`.

For stateful protocols like `FlushJob`, standard **move-based typestate** (`FlushJob::step(self) ->
StepOutcome`) paired with a `#[must_use]` / `linear FailedFlush` enforces that partial `.run` files
are always retired on failure or abort — with zero `failed: bool` flags.

---

## 6. Total Code, Decidable Refinements & Zero-Copy Layouts

### 6.1 Decidable Range Refinements (No General SMT in the Compiler)

The compiler checks **only decidable linear integer arithmetic** (Presburger / range intervals):

```rust
pub type ProbeCount = u8 where self >= 1 && self <= 30;
pub type BitCount   = u64 where self >= 64 && self % 64 == 0;
```

- Eliminates bounds checks on `slice[i]` when `i < slice.len()` is proven by range intervals or
  loop bounds.
- Keeps compile times fast and predictable (no Z3 timeouts on `bvmul`/`bvurem`/`forall`/`f64`).
- Complex functional proofs (MVCC drop rules, WAL recovery prefix durability, varint round-trips)
  run **offline** via targeted `cargo kani` / Verus harnesses on pure functions, not inside the
  edit-compile loop.

### 6.2 Zero-Copy On-Disk Layouts

```rust
#[layout(packed, size = 64, align = 1)]
#[bytemuck_safe] // all bit patterns valid; semantic validation is explicit via `Result`
pub struct RunFooter {
    pub index_off:   le<u64>,
    pub index_len:   le<u32>,
    pub filter_off:  le<u64>,
    pub filter_len:  le<u32>,
    pub dir_len:     le<u32>,
    pub props_off:   le<u64>,
    pub props_len:   le<u32>,
    pub meta_crc:    le<u32>,
    pub block_count: le<u32>,
    pub file_id:     le<u64>,
    pub magic:       [u8; 4],
    pub footer_crc:  le<u32>,
}
const _: () = assert!(size_of::<RunFooter>() == 64);
```

Byte reinterpretation (`RunFooter::view(bytes)`) is 100% safe and zero-copy; semantic checks
(magic, CRC-32C, file length, bounds) remain explicit fallible `Result` functions.

---

## 7. Explicit Non-Goals (Cut to Keep the Language Small & Sound)

To prevent RizzLang from turning into a multi-year research compiler, the following features are
**explicitly out of scope**:

| Cut Feature | Why It Was Cut | Pragmatic Replacement |
| --- | --- | --- |
| Linear types in `Vec`/`Option`/`Iterator`/closures/`select!` | Requires parametric linearity across the entire stdlib and breaks combinator ergonomics. | Stack-only linear guards + fixed `IoBatch<N>` primitive + move typestate. |
| Static `LockKey<Rank>` in the type system | Breaks on same-rank locks (row locks, FK/DDL), B-tree latch crabbing, and error paths. | Lock-free memory arbitration + existing debug lock-rank checker + `loom`/`shuttle`. |
| Effect polymorphism across `dyn Trait`, closures, and `Drop` | Requires full capture checking (open PL research). | Monomorphic `with` capabilities + explicit `PoolId` on owned buffers. |
| Compiler-integrated general SMT (`forall`, `Set`, `f64`, symbolic `bvmul`/`bvurem`) | Brittle solver timeouts hurt iteration speed. | Decidable range refinements in compiler + offline `kani`/Verus on pure kernels. |
| Static `#[stack_bound(max_bytes = N)]` | True frame size depends on LLVM regalloc/inlining, unknowable pre-codegen. | `#![forbid(recursion)]` + explicit depth fuel + iterative tree walk/drop. |
| Custom `comptime`, custom portable `simd`, and `stage(runtime)` TPDE JIT | Massive compiler surface; orthogonal to OOM-free storage reliability. | `const fn`, vectorized columnar batches, benchmarked platform SIMD where proven faster. |
| `O_DIRECT` forced on unaligned small compressed blocks | `.run` files have 32 B headers and 10 B–4 KiB LZ4 blocks; unaligned `O_DIRECT` yields `EINVAL` or 2× read amplification. | Buffered `io_uring` for variable-size `.run` reads; `O_DIRECT` only for page-aligned WAL / fixed-page formats after benchmarking. |

---

## 8. Validation-First Implementation Plan

1. **Step 1 — Validate the Memory Hypothesis First ([`slab-cache/`](slab-cache/)):** Build and
   benchmark the 128 KiB relocatable `SlabCache` + lock-free `MemoryArbitrator` in **100% safe
   Rust** head-to-head against `crates/rizzdb-lsm/src/cache.rs` (measuring real RSS/live heap drift,
   16 MiB tight budgets, large-object handling, P99 compaction latency, and pin-starvation
   resilience).
2. **Step 2 — Measure `io_uring` & Zero-Copy Wire Formats in Rust:** Validate buffered vs.
   `O_DIRECT` `io_uring` batch reads and `#[repr(C, packed)]` + `le<T>` codecs directly against
   `rizzdb-log` / `rizzdb-lsm`.
3. **Step 3 — Surface Checker Only If Needed:** Only build a lightweight `.rz` linter/transpiler
   (checking no-global-heap, `with` capabilities, `no_panic`, `#![forbid(recursion)]`, and
   stack-only linear guards) if the Phase-B runtime measurably outperforms `ADR-0113` + `xtask`.
