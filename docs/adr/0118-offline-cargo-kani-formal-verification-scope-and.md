# ADR-0118 — Offline cargo-kani formal verification scope and nightly CI gate

- **Status:** accepted
- **Created:** 2026-12-27
- **Related:** [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md), [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md), [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md)

## Context

Randomized property testing (`proptest`), coverage-guided fuzzing (`cargo-fuzz`), and deterministic
simulation (`SimVfs`, `Shuttle`) find deep integration bugs, but they sample input spaces rather
than proving invariants exhaustively over every bit pattern. Early formal-verification prototyping
demonstrated that CBMC-backed `cargo-kani` verifies pure database kernels (`BloomView`, `.run` wire
headers, MVCC drop rules, and memory-budget conservation) over all 64-bit symbolic inputs with zero
runtime overhead in production builds.

## Decision

Adopt `cargo-kani` (`kani-verifier 0.69.0`, CBMC) as an offline formal verification oracle gated
under `#[cfg(kani)]` across production RizzDB crates and enforced in `.github/workflows/nightly.yml`:

1. **Five targeted proof families (living beside production code in `*_kani.rs` modules):**
   - *Binary format & filter decoders (`rizzdb-wire`):* total panic-free decoding and section/length
     bounds for `.run` headers/footers, `.seg` headers/footers/block trailers, WAL segment/frame
     headers, portable Roaring headers (`roaring::validate_roaring_and_estimate_heap`), and
     `BloomView` panic-freedom + zero-false-negatives.
   - *Boundary & overflow arithmetic (`rizzdb-exec`, `rizzdb-index`):* `WindowFrame`/`IntBound`,
     `LAG`/`LEAD` offset & index clamping up to `i64::MIN..=i64::MAX`, sliding-rows ring-buffer
     bounds, `PreAggJoin`/`TopN` cardinality & limit arithmetic, and FTS `WAND` `doc_len`/`u64::MAX`
     sub-block bounds + BM25 upper-bound monotonicity.
   - *Value & ordering axioms (`rizzdb-core`):* `Value`, `SqlSetKey`, and `ArrayVal` `Eq`, `Ord`
     (reflexivity, antisymmetry, transitivity), and `Eq -> Hash` consistency including cross-type
     numeric/temporal/array set equality.
   - *Accounting & rollback state machines (`rizzdb-core`, `rizzdb-query`):* `TrackedVec` amortized
     reclaim & `MemoryManager` byte conservation, `SpeculativeGuard` drop/non-latching balance, and
     4-state `GucStack` savepoint `begin/set/set_local/rollback/commit` restoration.
   - *Storage & transaction core invariants (`rizzdb-wire`, `rizzdb-log`):* MVCC
     `should_keep_version` and `should_keep_compaction_version` snapshot visibility across all
     `u64` timestamps, plus manifest `ComponentEdit::apply` monotonicity and format-gate
     classification.
2. **Workspace & `xtask` integration:**
   - Register `cfg(kani)` in `[workspace.lints.rust.unexpected_cfgs]` (`Cargo.toml`).
   - Treat `#[cfg(kani)]` items and `*_kani.rs` modules as verification code in `cargo xtask`
     (`count-lines`, `check-disallowed`, and `health`) alongside `cfg(loom)` and `cfg(shuttle)`.
   - Never name harnesses with the `loom_` substring (reserved for `cargo test --lib loom_`).
3. **Nightly CI policy (not push CI):**
   - Run all Kani harnesses in a dedicated `kani` job inside `.github/workflows/nightly.yml` with a
     pinned `kani-verifier` version (`0.69.0`), cached `~/.kani` + Cargo artifacts, and bounded job
     timeout (`30 min`), keeping push CI (`ci.yml`) fast and decoupled from Kani's bundled rustc.

## Alternatives considered

- **Running `cargo-kani` on every push in `ci.yml`:** Adds Kani's separate nightly toolchain
  download/compile overhead (~2–5 min) to every push; daily `nightly.yml` + on-demand local
  `cargo kani` provides exact regression detection without slowing push iteration.
- **Keeping proofs in a separate mirror crate (`experimental/`):** Mirror models drift from
  production code over time. Embedding `#[cfg(kani)] mod verify_kani;` directly inside each owning
  production crate guarantees CBMC checks the exact functions compiled into RizzDB.

## Consequences

- Every proof family verifies production functions directly with zero impact on release binary size,
  compilation time, or `no_std` guarantees.
- Adding a new harness requires bounded loop unwinding (`#[kani::unwind(..)]`) and avoiding
  unnecessary symbolic 64-bit division blowups so the nightly `kani` job completes well within its
  budget.

*Current specification:* [Crates, Errors & Static Gates](../internals/crates-and-errors.md).
