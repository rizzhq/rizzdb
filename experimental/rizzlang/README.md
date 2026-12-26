# RizzLang

**RizzLang** is a radically stripped-down systems language study built for one narrow domain:
**single-node / storage-engine database internals** that must use ~90–95% of physical RAM without
OOM crashes, survive untrusted queries and storage faults without panics, and run deterministically
under simulation.

Instead of inventing a general-purpose research language, RizzLang keeps the **safe core of Rust**,
**cuts** ambient globals, implicit panics, and unwinding, and adds **five small, sound primitives**
directly targeted at storage and execution engines:

1. **No global heap** — unified physical `SlabEngine` + `Pool<Class>` + pull-based lock-free
   `MemoryArbitrator` (zero `Arbitrator -> Cache` callbacks, zero deadlock).
2. **Fallible-by-default allocation** (`Result<_, OutOfMemory>`) + coarse `Reserve -> Spend` chunks.
3. **Static monomorphic `with` capabilities** (no `dyn`, no heap-captured effects, zero ambient OS
   calls → air-tight deterministic simulation).
4. **Scoped stack-only `linear` guards** (`IoBatch`, `FileLease`, `FailedFlush`) + `panic = abort`
   (never stored in generic containers or crossed by unwinding).
5. **Zero-copy binary layouts** (`#[layout(packed)]`, `le<T>`, `const` size assertions) +
   decidable range refinements (`no_panic`, explicit overflow operators `+%`/`+|`/`+?`).

> **Status:** Pruned design spec, corrected `.rz` port of `rizzdb-lsm`, and runnable Phase-B Rust
> prototype ([`slab-cache/`](slab-cache/)) benchmarking the relocatable slab architecture head-to-head
> against `crates/rizzdb-lsm/src/cache.rs`.

## Contents

- **[`DESIGN.md`](DESIGN.md)** — Focused language spec, explicit Non-Goals / Cuts, and memory model.
- **[`PROTOTYPE_PLAN.md`](PROTOTYPE_PLAN.md)** — Hypothesis-driven validation plan (Tracks 1–5)
  with quantitative pass/fail criteria and benchmark results.
- **[`examples/rizzdb_lsm/`](examples/rizzdb_lsm/README.md)** — Corrected, simplified `.rz` port of
  `rizzdb-lsm` (`cache.rz`, `bloom.rz`, `run.rz`, `flush.rz`).
- **[`slab-cache/`](slab-cache/)** — Runnable, 100% safe Rust prototype of the Phase-B physical slab
  cache and lock-free `MemoryArbitrator`, with tests and head-to-head benchmarks.
