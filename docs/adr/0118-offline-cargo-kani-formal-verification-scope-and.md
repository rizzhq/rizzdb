# ADR-0118 — Offline cargo-kani formal verification scope and nightly CI gate

- **Status:** accepted
- **Created:** 2026-12-27
- **Amended by:** [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md), [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md), [ADR-0124](0124-typed-copy-error-enums-on-low-level-storage-and.md)
- **Related:** [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)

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

## Amendments

### 2026-12-29

Expanded offline CBMC formal verification coverage and wired `rizzdb-lsm` and `rizzdb-server`
into `scripts/check-kani.py` (enforced by `.github/workflows/nightly.yml` and `kani.yml`):

- **`rizzdb-core` (`verify_kani.rs`):** Added proofs for order-preserving float/signed-integer key
  codecs (`float32_bits`/`unfloat32_bits`, `float_bits`/`unfloat_bits`, ASC & DESC), NUL-escaped
  prefix-free `Text` key encoding (`encode_text_bytes_into`), `Key::succ` (`succ_bytes_into`),
  `KeyRange::{intersect, is_empty, contains, to_index_range}`, Gregorian calendar & `Date ->
  TimestampMicros` bijection, and PostgreSQL OID / lossless-cast invariants.
- **`rizzdb-lsm` (`verify_kani.rs`):** Added proofs for column bit-packing (`width_of`,
  `packed_len`, `pack`, `unpack_one` across widths `0..=64`), `Zone::may_match` zero-false-negatives
  for `Int64`, `F64`, and truncated/rounded `Text` zone maps, `ForHdr` parse/get overflow-freedom
  & `put_for_u64` roundtrip, `Delta2`/`FloatXor` `zigzag` bijection & panic-free block decoding,
  and safe-Rust LZ4 block decompression (`lz4::decompress_block_into`). Replaced heap-allocated
  `String` errors on these low-level decode boundaries with zero-allocation `Copy` error enums
  (`Lz4DecodeError`, `ForDecodeError`, `TsDecodeError`) so both production decoders and CBMC avoid
  `core::fmt::num` formatting overhead.
- **`rizzdb-server` (`verify_kani.rs`):** Added proofs for pre-auth PostgreSQL v3.0 startup
  control classification (`classify_startup_control`), big-endian frame readers (`read_i16_opt`,
  `read_i32_opt`), constant-time SCRAM proof comparison (`constant_time_eq`), strict Base64
  decoding (`base64_decode_bytes`), and X.509 DER `signatureAlgorithm` OID parsing
  (`x509_signature_algorithm_oid`).

### 2026-12-28 — [ADR-0121](0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)

Adds an unbounded `cargo kani` induction harness over the production `no_std` `ArbitratorAccounting` slab-conservation kernel.

### 2026-12-28 — [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md)

Adds an unbounded `cargo kani` induction harness (`kani_slab_slot_bitmap_and_pin_invariants`) over `SlabSlotBitmap`.

### 2026-12-29 — [ADR-0124](0124-typed-copy-error-enums-on-low-level-storage-and.md)

Eliminates `Result<_, String>` across low-level storage and wire decoders so Kani verifies production decoders directly without formatting blowups.
