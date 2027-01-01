# Crate Boundaries, Error Architecture & Static Verification

This specification defines RizzDB's workspace crate dependency DAG, `#![no_std]` tiers, runtime
dependency and `unsafe` policies, zero-copy panic-free trust boundaries, error architecture, and
compile-time / formal verification gates. For system overview, memory allocators, and dynamic
testing/fuzzing oracles, see [architecture.md](architecture.md),
[memory-and-io.md](memory-and-io.md), [server-and-security.md](server-and-security.md), and
[testing.md](testing.md).

## 1. Workspace Crate Layering & Acyclic Dependency DAG

All 20 root workspace members form an acyclic dependency DAG enforced on every push by
`cargo xtask check-disallowed` (`WORKSPACE_DAG` in [`tools/xtask/src/lint/deps_rules.rs`](../../tools/xtask/src/lint/deps_rules.rs), inspecting
`cargo metadata --no-deps` across normal, dev, and build edges; self-dev edges excepted;
[ADR-0041](../adr/0041-foundation-crate-and-index-crate.md)):

| Crate | Allowed Workspace Normal Deps | Allowed Workspace Dev Deps | Role |
| --- | --- | --- | --- |
| `xtask` | *(none)* | *(none)* | Static lints, health checks, line/doc gates. |
| `rizzdb-seed` | *(none)* | *(none)* | Deterministic `RIZZDB_SEED` test helpers. |
| `rizzdb-wire` | *(none)* | *(none)* | Tier-1 pure `#![no_std]` wire decoders & MVCC kernels. |
| `rizzdb-core` | *(none)* | `rizzdb-seed` | Tier-2 `#![no_std]`+`alloc` types, schemas, `Batch`, errors, `MemoryManager`. |
| `rizzdb-sql` | `rizzdb-core` | *(none)* | Tier-2 `#![no_std]`+`alloc` SQL lexer, scanner, parser, `SqlBinder`, `SlotId` IR. |
| `rizzdb-funcs` | `rizzdb-core` | *(none)* | Pure scalar SQL built-ins, `index_eval`, Thompson NFA POSIX regex. |
| `rizzdb-model` | `rizzdb-core`, `rizzdb-seed` | *(none)* | Sequential MVCC reference model for verification. |
| `rizzdb-log` | `rizzdb-core`, `rizzdb-wire` | `rizzdb-model`, `rizzdb-seed` | `Vfs`/`StdVfs`/`SimVfs`, `IoBatch`, CRC-32C, WAL, manifest, checkpointer. |
| `rizzdb-sync` | `rizzdb-core`, `rizzdb-log` | *(none)* | `loom`/`shuttle` switch, lock ranks/section guard, `Clock`, `RootCell`, commit stream. |
| `rizzdb-lsm` | `rizzdb-core`, `rizzdb-log`, `rizzdb-wire` | `rizzdb-seed` | Row/column `.run` formats, encodings, `BlockCache`, `FilePool`, compaction. |
| `rizzdb-store` | `rizzdb-sync`, `rizzdb-core`, `rizzdb-funcs`, `rizzdb-log`, `rizzdb-lsm` | `rizzdb-seed` | `LsmAuthority`, `TableReader`, `RowCache`, `BlobCatalog`, `RefAuthority`. |
| `rizzdb-index` | `rizzdb-sync`, `rizzdb-core`, `rizzdb-funcs`, `rizzdb-log`, `rizzdb-wire` | `rizzdb-seed` | Ordered keys, `.seg` bitmap/JSON/FTS formats, signed deltas, `SyncReps`. |
| `rizzdb-seg` | `rizzdb-sync`, `rizzdb-core`, `rizzdb-index`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-store` | `rizzdb-seed` | `SegmentedIndexStore<F>`, `SegmentFamily`, parallel builds, GC, recovery. |
| `rizzdb-txn` | `rizzdb-sync`, `rizzdb-core`, `rizzdb-index`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-seg`, `rizzdb-store` | `rizzdb-model`, `rizzdb-seed` | `Engine`, `Txn`, `SnapshotRegistry`, `ConflictTable`, `RowLockTable`, group commit, DDL. |
| `rizzdb-exec` | `rizzdb-core`, `rizzdb-funcs`, `rizzdb-sql`, `rizzdb-txn` | `rizzdb-log`, `rizzdb-seed` | Relational algebra, optimizer, vectorized push/pull operators, spill, `EXPLAIN`. |
| `rizzdb-query` | `rizzdb-core`, `rizzdb-exec`, `rizzdb-sql`, `rizzdb-txn` | `rizzdb-log`, `rizzdb-model`, `rizzdb-seed` | Public SQL entry, `SqlSession`, `GucStack`, DDL/sequences, `COPY`, `pg_catalog`. |
| `rizzdb` | `rizzdb-core`, `rizzdb-log`, `rizzdb-query`, `rizzdb-txn` | *(none)* | Embedded Rust facade & `DatabaseMetrics` (zero server/TLS deps). |
| `rizzdb-server` | `rizzdb`, `rizzdb-core`, `rizzdb-log`, `rizzdb-query`, `rizzdb-txn` | *(none)* | Standalone PostgreSQL v3.0 server, CLI, TLS/SCRAM, HTTP probes/metrics. |
| `rizzdb-demo-shop` | `rizzdb` | `rizzdb-server` | Showcase app ([`demo/shop`](../../demo/shop)); links `rizzdb-server` only in integration tests. |
| `rizzdb-bench` | `rizzdb`, `rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-model` *(opt `verify`)*, `rizzdb-query`, `rizzdb-txn` | `rizzdb-seed` | Benchmarks, simulator, and allocator/resource oracles. |

Key boundary invariants enforced statically alongside `WORKSPACE_DAG`:

- **External-dependency allowlists:** `rizzdb-sync` may depend only on `{rizzdb-core, rizzdb-log,
  loom, shuttle}`; `rizzdb-index` may depend only on `{rizzdb-core, rizzdb-funcs, rizzdb-log,
  rizzdb-sync, rizzdb-wire, roaring, zerocopy, loom}` (plus dev `{rizzdb-seed, proptest, rand,
  rand_chacha}`), never on `rizzdb-lsm` or `crc32c`.
- **Clean layer decoupling:** `rizzdb-sql` consumes catalog metadata solely through `CatalogLookup`
  ([ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md)); `rizzdb-funcs` depends
  only on `rizzdb-core` so `rizzdb-index` and `rizzdb-store` evaluate deterministic partial/expression
  index keys without coupling to `rizzdb-sql` or `rizzdb-exec`; `rizzdb-index` reads table rows
  through generic `RowSource` (zero dynamic dispatch); `rizzdb` never depends on `rizzdb-server`.
- **Lock re-export & `#[doc(hidden)]` privacy ([`deps_rules.rs`](../../tools/xtask/src/lint/deps_rules.rs)):** Because commit-section and
  publication primitives live in `rizzdb-sync` ([ADR-0019](../adr/0019-lock-hold-invariant.md)),
  `lock_reexports` requires [`rizzdb-txn/src/locks.rs`](../../crates/rizzdb-txn/src/locks.rs) to re-export exactly `{BUCKETS, LockClass,
  LockStats, LockStatsSnapshot, WORK_BOUND, rank}` and `rizzdb-txn/src/lib.rs` to re-export only
  `WaitHistogram`. `hidden_calls` forbids `rizzdb-query` and `rizzdb-bench` from naming
  `{Subscription, Published, LockStats, WaitHistogram, Timed, subscribe_at_current}` or calling
  hidden methods (`with_locks`, `without_patches`, `queued_mutations`, `lock_ranked`, `lock_std`,
  `record_wait`, `as_request`, or non-query `.cancel()`).
- **Test-feature isolation ([`safety_rules.rs`](../../tools/xtask/src/lint/safety_rules.rs)):** `tree_features` asserts `cargo tree -e
  features,no-dev` never activates `testing` or `verify`. `testing_gates` and `test_feature_cfgs`
  require `pub`/`pub(crate)` `mod testing` / `struct TestHooks` to use exact `#[cfg(feature =
  "testing")]` (never `any(test, feature = "testing")`), `index_gates` enforces `feature = "testing"`
  on `rizzdb-index` test-support items, and `raw_parts_uses` forbids `Column::raw_parts_mut` outside
  tests.

## 2. Two-Tier `#![no_std]` Crate Boundary

`rustc` enforces a two-tier `#![no_std]` boundary verified on every push via
`cargo check --no-default-features -p rizzdb-wire -p rizzdb-core -p rizzdb-sql`
([ADR-0117](../adr/0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)):

1. **Tier 1 (`rizzdb-wire` — pure `#![no_std]`, zero `alloc`, zero `std`):** Owns zero-copy wire
   decoders (`.run`, `.seg`, WAL headers/frames, `BloomView`/`probes_for`) and pure MVCC version
   retention kernels (`should_keep_version`, `should_keep_compaction_version`). Depends solely on
   `zerocopy` (`default-features = false, features = ["derive"]`), guaranteeing 0 B heap allocation
   and 0 OS syscalls by construction. `rizzdb-log`, `rizzdb-lsm`, and `rizzdb-index` delegate to
   `rizzdb-wire` and pass their hardware-accelerated `crc32c` callback at the boundary.
2. **Tier 2 (`rizzdb-core` & `rizzdb-sql` — `#![no_std]` + `alloc`):** Both declare `default =
   ["std"]` and `#![cfg_attr(not(feature = "std"), no_std)]` with `extern crate alloc;`. OS/std
   hooks (`profile`, `CountingAlloc<System>`, `QueryAllocScope`, `OnceLock` hooks, `std::io::Write`,
   `catch_unwind`, `thread::panicking`) are gated behind `#[cfg(feature = "std")]`. IEEE-754 float
   helpers (`trunc`, `fract`, `floor`, `ceil`, `round_ties_even`, `pow10`) use pure bit/loop
   implementations under `not(feature = "std")`.

## 3. Minimal Dependency Surface & `unsafe` Confinement

- **Minimal runtime dependencies ([ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md)):**
  Workspace uses Rust `edition = "2024"`, `rust-version = "1.100"`, and centralized
  `[workspace.dependencies]`. Normal production builds compile zero `tokio`, zero HTTP transport
  crates, and zero `thiserror` (`Display` and `core::error::Error` are hand-implemented). Key
  single-authority runtime dependencies:
  - **CRC-32C:** `crc-fast` (`features = ["std"]` for runtime SIMD dispatch) solely in `rizzdb-log`.
  - **Timezone data:** `jiff-tzdb` (`1.0`, `#![no_std]`, zero transitive deps) in `rizzdb-core`.
  - **Randomness:** `getrandom = "0.4"` in `rizzdb-log` for `StdVfs::random_u64` and ephemeral
    `SimVfs`; `SimVfs::new(seed)` uses a self-contained `xoshiro256++` PRNG (`rand`/`rand_chacha`
    stay in `dev-dependencies` except CSPRNG `SysRng` in `rizzdb-server`).
  - **Linux async I/O & server signals:** Linux-only `io-uring = "0.7"` in `rizzdb-log`
    ([ADR-0123](../adr/0123-closure-scoped-io-uring-iobatch-over-workslabs.md)); `signal-hook`
    (`0.3`, `default-features = false`) and Unix `rustix` (`["event", "fs", "net", "param",
    "process"]`) in `rizzdb-server` ([ADR-0110](../adr/0110-event-driven-server-runtime-pre-auth.md)).
  - **Optional TLS:** `rustls` + `rustls-pki-types` sit behind `default = ["tls"]` on
    `rizzdb-server` (`--no-default-features` keeps `TlsConfig` in the API and returns
    `Error::Unsupported` if `config.tls` is set).
- **Workspace lints & overflow checks ([`Cargo.toml`](../../Cargo.toml)):** `[workspace.lints.rust]` denies
  `unsafe_code` and `unused_must_use`, warns on `missing_docs`, and registers
  `cfg(loom | shuttle | kani)`. `[workspace.lints.clippy]` denies `all`, `dbg_macro`, `exit`,
  `mem_forget`, `todo`, `undocumented_unsafe_blocks`, `unimplemented`, and `unwrap_used` (plus
  crate-wide `#![deny(clippy::expect_used)]` on `rizzdb-server`). `[profile.release]` enables
  `overflow-checks = true` for all RizzDB crates (disabled only on third-party `roaring` SIMD loops).
- **Audited `unsafe` confinement:** `cargo xtask check-disallowed` (`unsafe_words`) enforces that
  exactly two production files in the workspace may contain `unsafe`:
  1. [`crates/rizzdb-core/src/memory/alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs) — custom Rust 1.100 `Allocator` / `CountingAlloc`
     ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)).
  2. [`crates/rizzdb-log/src/vfs/io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs) — closure-scoped Linux `io_uring` `IoBatch` backend
     ([ADR-0123](../adr/0123-closure-scoped-io-uring-iobatch-over-workslabs.md)).

## 4. Zero-Copy Binary Layouts & Panic-Free Trust Boundaries

All fixed-size headers, footers, and trailers on untrusted disk or network boundaries are defined as
`#[repr(C, packed)]` structs deriving `zerocopy::{FromBytes, KnownLayout, Immutable, Unaligned}`
with explicit endian types (`LeU32`/`LeU64` for storage; `BeI16`/`BeI32`/`BeI64`/`BeU32` for
`pgwire`) and compile-time `const _: () = assert!(size_of::<T>() == EXPECTED_LEN);` guards
([ADR-0116](../adr/0116-zerocopy-binary-layouts-and-panic-free-trust.md)):

- **`.run` ([ADR-0014](../adr/0014-lsm-row-store.md), [ADR-0015](../adr/0015-column-primary-tables.md)):**
  `RunHeaderWire` (32 B), `RunFooterWire` (64 B) in `rizzdb-wire`.
- **Bloom filters:** `BloomHeaderWire` (9 B) and zero-allocation borrowed `BloomView<'a>` (`&'a
  [LeU64]`, fixed-point `probes_for`, gated at 0 B heap allocation under `QueryAllocScope`).
- **`.seg` ([ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md)):**
  `SegHeaderWire` (8 B), `SegFooterWire` (48 B), `SegBlockTrailerWire` (4 B) in `rizzdb-wire`.
- **WAL ([ADR-0002](../adr/0002-logical-only-wal.md)):** `WalSegmentHeaderWire` (28 B),
  `WalFrameHeaderWire` (16 B) in `rizzdb-wire`.
- **Panic-free lint barrier ([ADR-0136](../adr/0136-panic-free-clippy-denials-on-untrusted-boundaries.md)):** `rizzdb-wire` (crate-wide), `rizzdb_server::wire::frame::decode`, and
  `rizzdb_sql::{lexer, parser}` cursor methods enforce `#[deny(clippy::indexing_slicing,
  clippy::expect_used, clippy::panic, clippy::unreachable, clippy::arithmetic_side_effects)]`,
  guaranteeing untrusted inputs always return structured errors and never panic.

## 5. Error Architecture, Compact Layout & Exhaustive SQLSTATE

RizzDB enforces a three-tier error architecture with zero string-matched classification and strict
stack-size ceilings ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md),
[ADR-0126](../adr/0126-compact-32-byte-error-layout-enum-generated.md)):

- **Tier 1 — `Copy` zero-allocation decoders:** Low-level storage, codec, and wire decoders return
  `#[derive(Clone, Copy, Debug, PartialEq, Eq)]` error enums implementing `Display` and
  `core::error::Error` with only `Copy` metadata (`BloomDecodeError` in `rizzdb-wire`;
  `ColumnTypeMismatch` in `rizzdb-core`; `CodecError`, `ManifestError`, `EditDecodeError` in
  `rizzdb-log`, plus typed `ReplayValidationError` on semantic replay; `Lz4DecodeError`,
  `FsstDecodeError`, `ForDecodeError`, `TsDecodeError`, `ColumnDecodeError`, `BlockDecodeError` in
  `rizzdb-lsm`). Human-readable prose is formatted lazily only when crossing to `rizzdb_core::Error`.
- **Tier 2 — Public `rizzdb_core::Error` (`#[non_exhaustive]`):** Shared engine, SQL, and server
  error type ([`crates/rizzdb-core/src/error.rs`](../../crates/rizzdb-core/src/error.rs)). `DecodeError::{Corrupt(String), Error(Error)}`
  separates format corruption from operational blob-read errors (`MemoryBudgetExceeded`, `Io`;
  [ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)). Zero production library
  modules may return `Result<_, String>` (`result_string_errors` lint across `crates/*/src/`,
  excluding `rizzdb-bench`, [`demo/shop`](../../demo/shop), `src/bin/`, `testing*`, and test/kani cfgs; typed
  `TypeAgreementError`, `AgreementError`, and `SegmentMonotonicityError` cover oracle/recovery
  helpers).
- **Compact 32-byte layout & size gates:** Ten cold-path multi-field variants are boxed
  (`Box<IoError>`, `Box<CorruptedFileError>` for `WalCorrupted`/`StorageCorrupted`,
  `Box<CheckpointCorruptedError>`, `Box<WriteStalledError>`, `Box<NotCoveredError>`,
  `Box<UnsupportedFormatError>`, `Box<ConstraintViolation>` for `CheckViolation`/
  `ForeignKeyViolation`/`RestrictViolation`), and `ConflictTarget::IndexKey::key` is `Box<Key>`
  (keeping `Row`/`Key` inline). Small-domain variants generate canonical PostgreSQL prose from
  `Copy` enums with zero heap allocation: `InvalidArgumentForLogarithm` (unit),
  `InvalidArgumentForPower { kind: PowerErrorKind }`, `StringDataRightTruncation { kind:
  CharTypeKind, max_len: u32 }`, and `QueryCancelled { kind: CancelKind, detail: Option<Box<str>> }`
  (zero-alloc `Error::cancelled(kind)` via `CancelKind::message()`).
  - Compile-time 64-bit `const assert!` guards: `ConflictTarget <= 24 B`; `Error`, `Result<()>`,
    `Result<Value>`, `DecodeError <= 32 B`; `ManifestError <= 56 B`; `EditDecodeError <= 64 B`.
  - [`clippy.toml`](../../clippy.toml) sets `large-error-threshold = 65` (one 64-byte cache line across all workspace
    `Result<_, E>` types).
- **Typed error kinds & exhaustive single-authority classification:**
  - `Error::InvalidQuery { kind: QueryErrorKind, message }`, `Error::InvalidSchema { kind:
    SchemaErrorKind, message }`, `Error::QueryCancelled { kind: CancelKind, detail }`,
    `Error::DependentObjectsStillExist`, and `Error::NotAnLsmTable { table }` carry structured kinds
    from the producer. Server wire transport uses typed `CopyError` and
    `ClientStream::statement_timed_out()`.
  - `Error::sqlstate(&self) -> &'static str` and `Error::recovery_class(&self) -> ErrorRecoveryClass`
    (`CancelledOrBudget`, `SnapshotOrClosed`, `Io`, `Other`) live directly on `rizzdb_core::Error`
    with zero wildcard arms, so `rustc` rejects any new variant lacking an explicit SQLSTATE or
    recovery class (`SnapshotTooOld -> 72000`, `Closed -> 57P01`, `Io -> 58030`, `*Corrupted ->
    XX001`, `CancelKind::MemoryPressure -> 53200`).
  - [`tools/xtask/src/lint/error_rules.rs`](../../tools/xtask/src/lint/error_rules.rs) enforces `result_string_errors`, `error_string_matching`
    (forbidding `.contains`/`.starts_with`/`.ends_with`/`.find`/literal equality on `Error`
    `message`/`reason`/`detail`/boxed fields or `.to_string()`), and `error_classifier_wildcards`
    (banning wildcard/catch-all arms in `sqlstate`, `recovery_class`, and `classify_*_err`).

## 6. Static Governance, Trait Conformance & Offline Formal Verification

- **Fail-closed AST linting & escape-hatch governance ([ADR-0134](../adr/0134-fail-closed-ast-lints-and-allowlisted-escape-hatches.md)):**
  Every `syn`-based lint in [`tools/xtask/src/lint/`](../../tools/xtask/src/lint/) fails closed on parse errors. [`clippy.toml`](../../clippy.toml)
  disallows ambient OS/FS/sleep/process APIs (`Path::{exists, try_exists, is_file, is_dir, metadata,
  symlink_metadata, canonicalize, read_dir}`, `File::{options, create_new}`, `std::fs::{hard_link,
  remove_dir, symlink_metadata, set_permissions, exists}`, `std::thread::{sleep, park,
  park_timeout}`, `Command::new`; [ADR-0011](../adr/0011-deterministic-io-and-simulation.md)).
  `disallowed_allow_attrs` restricts production `allow`/`expect`/non-test `cfg_attr` suppressions of
  `disallowed_methods`/`disallowed_types` to an explicit per-file allowlist
  (`DISALLOWED_ALLOW_FILES`, failing on stale entries). `forbidden_prod_lint_attrs` bans production
  suppressions of `result_large_err`, `unwrap_used`, `todo`, `unimplemented`, `dbg_macro`, and
  `undocumented_unsafe_blocks`. Memory/query AST gates cover `untracked_struct_collections` (structs
  and enum variants), `byte_estimator_wildcards` (including catch-all ident arms), crate-wide
  opt-out `budgeted_blob_reads`, `unmetered_decode_calls`, and `query_limits` (incl. `MAX_WINDOWS`).
- **Automated trait conformance & wrapper forwarding ([`tools/xtask/src/lint/trait_rules.rs`](../../tools/xtask/src/lint/trait_rules.rs); [ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)):**
  - `REGULATED_TRAITS` governs 22 core contract traits (`Vfs`, `Clock`, `Executor`, `EventSink`,
    `BlobReader`, `Resources`, `Charge`, `LockModeOps`, `SegmentDelta`, `SegmentReader`,
    `SegmentCache`, `SegmentFamily`, `DerivedIndexStore`, `DocLenVisitor`, `TableReader`,
    `ApplySink`, `Gc`, `ReplayTarget`, `CatalogView`, `Storage`, `Reader`, `HistoryTarget`), failing
    CI if any production or shared test-infra `impl` is missing from its conformance registry, is
    stale, or lacks a referencing conformance test file.
  - `FORWARDING_WRAPPERS` verifies 13 delegating wrappers (`CheckedVfs`, `CheckedFile`,
    `CheckedReadFile`, `BudgetedBlobReader`, `SoftResources`, `OnIndexCancelResources`,
    `EnumOverlayResources`, `TxnSpillResources`, `FaultyTable` for `TableReader`/`ApplySink`/`Gc`,
    `CatalogStorage`, `CatalogReader`) forward every trait method—including defaulted methods—unless
    explicitly exempted.
- **Offline `cargo-kani` CBMC formal verification ([ADR-0118](../adr/0118-offline-cargo-kani-formal-verification-scope-and.md)):**
  Pinned `kani-verifier 0.69.0` runs nightly ([`scripts/check-kani.py`](../../scripts/check-kani.py), process-group timeout
  cleanup) over `#[cfg(kani)] mod verify_kani;` embedded directly in 8 production crates
  (`rizzdb-wire`, `rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-exec`, `rizzdb-index`,
  `rizzdb-query`, `rizzdb-server`; harnesses never contain the `loom_` substring):
  - *Binary, codec & wire decoders:* `.run`/`.seg`/WAL/Roaring/`BloomView` panic-freedom + zero false
    negatives (`rizzdb-wire`); column bit-packing, `Zone::may_match` zero false negatives, `ForHdr`,
    `Delta2`/`FloatXor`, safe-Rust LZ4 (`rizzdb-lsm`); `pgwire` startup/BE framing,
    `constant_time_eq`, strict Base64, X.509 DER OID parsing (`rizzdb-server`).
  - *Boundary & overflow arithmetic:* `WindowFrame`/`IntBound`, `LAG`/`LEAD` clamping, sliding ring
    buffers, `PreAggJoin`/`TopN` limits (`rizzdb-exec`), FTS `WAND` bounds & BM25 monotonicity
    (`rizzdb-index`).
  - *Value, key-codec & ordering axioms (`rizzdb-core`):* `Value`/`SqlSetKey`/`ArrayVal` `Eq`/`Ord`/
    `Hash`, order-preserving float/int/NUL-escaped text key codecs, `Key::succ`, `KeyRange`,
    Gregorian `Date`/`TimestampMicros`, PostgreSQL OID & lossless-cast invariants.
  - *Accounting, slab & rollback state machines:* `TrackedVec`/`MemoryManager` conservation,
    `SpeculativeGuard`, 4-state `GucStack` savepoint restoration (`rizzdb-core`, `rizzdb-query`),
    plus unbounded induction proofs over `ArbitratorAccounting`
    ([ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)) and
    `SlabSlotBitmap` ([ADR-0122](../adr/0122-sizeclassslabcache-and-unified-blockcache.md)).
  - *Storage & MVCC kernels:* `should_keep_version`, `should_keep_compaction_version`
    (`rizzdb-wire`), manifest `ComponentEdit::apply` monotonicity & format-gate classification
    ([ADR-0036](../adr/0036-manifest-edit-log.md); `rizzdb-log`).
- **Runtime correctness & resource oracles:** Dynamic oracles—including the Type & Value Agreement
  Oracle (`check_type_agreement`, release `type-oracle` `Column::push` assertion, bind-once parity),
  the child-process Hard-Cap Resource Oracle ([`crates/rizzdb-bench/tests/resource/`](../../crates/rizzdb-bench/tests/resource/) under
  `CountingAlloc`), and the `N`-vs-`4N` Allocator Drift & OOM Oracles—are specified in
  [testing.md](testing.md).
