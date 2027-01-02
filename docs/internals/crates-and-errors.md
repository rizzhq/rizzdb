# Crate Boundaries, Error Architecture & Static Verification

## At a Glance

RizzDB enforces its architecture at **compile time and CI time** rather than relying on convention.
Twenty workspace crates form a verified acyclic DAG with a **two-tier `#![no_std]` boundary**
(`rizzdb-wire` zero-`alloc` pure decoders; `rizzdb-core` and `rizzdb-sql` `#![no_std]` + `alloc`),
only **two audited `unsafe` files**, a compact **32-byte `Error`** with compiler-checked exhaustive
SQLSTATE classification, and fail-closed `syn` AST lints plus nightly `cargo-kani` CBMC proofs.

```mermaid
flowchart TB
    subgraph t1["Tier 1: pure #![no_std] (0 alloc, 0 std)"]
        wire["rizzdb-wire\nzerocopy wire headers, BloomView, MVCC kernels"]
    end
    subgraph t2["Tier 2: #![no_std] + alloc"]
        core["rizzdb-core\ntypes, Value, Batch, Error <= 32 B, MemoryManager"]
        sql["rizzdb-sql\nlexer, parser, SqlBinder, SlotId IR"]
        sql --> core
    end
    subgraph t3["Tier 3: Engine & Server (std, safe Rust)"]
        eng["rizzdb-log / sync / lsm / store / index / seg / txn"]
        exec["rizzdb-funcs / exec / query / rizzdb / rizzdb-server"]
        eng --> wire
        eng --> core
        exec --> sql
        exec --> eng
    end
```

### Core Invariants

1. **Acyclic workspace DAG & minimal dependencies:** `WORKSPACE_DAG` in
   [`deps_rules.rs`](../../tools/xtask/src/lint/deps_rules.rs) checks every normal/dev/build edge;
   production builds compile zero `tokio`, zero HTTP transport crates, and zero `thiserror`, with
   `overflow-checks = true` in release.
2. **Only two `unsafe` production modules:**
   [`crates/rizzdb-core/src/memory/alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs) and
   [`crates/rizzdb-log/src/vfs/io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs) —
   everything else denies `unsafe_code`.
3. **Panic-free untrusted boundaries:** `rizzdb-wire`, `rizzdb_server::wire::frame::decode`, and
   `rizzdb_sql::{lexer, parser}` deny `indexing_slicing`, `expect_used`, `panic`, `unreachable`, and
   `arithmetic_side_effects`.
4. **Compact 32-byte `Error`, zero string matching:** `Error`, `Result<()>`, `Result<Value>`, and
   `DecodeError` are compile-time asserted `<= 32 B`; `Error::sqlstate()` and
   `Error::recovery_class()` have zero wildcard arms, and `Result<_, String>` is banned in
   production library code.
5. **Fail-closed AST & trait-conformance gates:** Every `xtask` lint fails closed on parse errors,
   polices 22 `REGULATED_TRAITS` and 13 `FORWARDING_WRAPPERS`, and verifies allowlisted escape
   hatches against stale entries.

### Code Map

| Path | Responsibility | Key Entry Points |
| --- | --- | --- |
| [`Cargo.toml`](../../Cargo.toml), [`clippy.toml`](../../clippy.toml) | Workspace lints, release overflow checks, disallowed OS/FS APIs, `large-error-threshold = 65` | `[workspace.lints]`, `[workspace.dependencies]` |
| [`crates/rizzdb-core/src/error.rs`](../../crates/rizzdb-core/src/error.rs) | Compact `Error`, `QueryErrorKind`, `SchemaErrorKind`, `CancelKind`, `sqlstate()`, `recovery_class()` | `Error`, `DecodeError`, `ErrorRecoveryClass` |
| [`tools/xtask/src/lint/`](../../tools/xtask/src/lint/) | Fail-closed `syn` AST lints, DAG, errors, memory, recursion, docs, trait registries | [`deps_rules.rs`](../../tools/xtask/src/lint/deps_rules.rs), [`error_rules.rs`](../../tools/xtask/src/lint/error_rules.rs), [`safety_rules.rs`](../../tools/xtask/src/lint/safety_rules.rs), [`trait_rules.rs`](../../tools/xtask/src/lint/trait_rules.rs) |
| [`scripts/check-kani.py`](../../scripts/check-kani.py) | Nightly CBMC formal verification runner across 8 production crates | `#[cfg(kani)] mod verify_kani;` |

*Related specs:* [architecture.md](architecture.md) · [memory-and-io.md](memory-and-io.md) ·
[server-and-security.md](server-and-security.md) · [testing.md](testing.md)

---

## 1. Workspace Crate Layering & Acyclic Dependency DAG

All 20 root workspace members form an acyclic DAG verified on every push by
`cargo xtask check-disallowed` (`WORKSPACE_DAG` in
[`deps_rules.rs`](../../tools/xtask/src/lint/deps_rules.rs), inspecting `cargo metadata --no-deps`;
[ADR-0041](../adr/0041-foundation-crate-and-index-crate.md)):

| Crate | Allowed Workspace Normal Deps | Allowed Workspace Dev Deps | Role |
| --- | --- | --- | --- |
| `xtask` | *(none)* | *(none)* | Static lints, health checks, line/doc gates |
| `rizzdb-seed` | *(none)* | *(none)* | Deterministic `RIZZDB_SEED` test helpers |
| `rizzdb-wire` | *(none)* | *(none)* | Tier-1 pure `#![no_std]` wire decoders & MVCC kernels |
| `rizzdb-core` | *(none)* | `rizzdb-seed` | Tier-2 `#![no_std]`+`alloc` types, schemas, `Batch`, errors, `MemoryManager` |
| `rizzdb-sql` | `rizzdb-core` | *(none)* | Tier-2 `#![no_std]`+`alloc` SQL lexer, scanner, parser, `SqlBinder`, `SlotId` IR |
| `rizzdb-funcs` | `rizzdb-core` | *(none)* | Pure scalar SQL built-ins, `index_eval`, Thompson NFA POSIX regex |
| `rizzdb-model` | `rizzdb-core`, `rizzdb-seed` | *(none)* | Sequential MVCC reference model for verification |
| `rizzdb-log` | `rizzdb-core`, `rizzdb-wire` | `rizzdb-model`, `rizzdb-seed` | `Vfs`/`StdVfs`/`SimVfs`, `IoBatch`, CRC-32C, WAL, manifest, checkpointer |
| `rizzdb-sync` | `rizzdb-core`, `rizzdb-log` | *(none)* | `loom`/`shuttle` switch, lock ranks/section guard, `Clock`, `RootCell`, commit stream |
| `rizzdb-lsm` | `rizzdb-core`, `rizzdb-log`, `rizzdb-wire` | `rizzdb-seed` | Row/column `.run` formats, encodings, `BlockCache`, `FilePool`, compaction |
| `rizzdb-store` | `rizzdb-sync`, `rizzdb-core`, `rizzdb-funcs`, `rizzdb-log`, `rizzdb-lsm` | `rizzdb-seed` | `LsmAuthority`, `TableReader`, `RowCache`, `BlobCatalog`, `RefAuthority` |
| `rizzdb-index` | `rizzdb-sync`, `rizzdb-core`, `rizzdb-funcs`, `rizzdb-log`, `rizzdb-wire` | `rizzdb-seed` | Ordered keys, `.seg` bitmap/JSON/FTS formats, signed deltas, `SyncReps` |
| `rizzdb-seg` | `rizzdb-sync`, `rizzdb-core`, `rizzdb-index`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-store` | `rizzdb-seed` | `SegmentedIndexStore<F>`, `SegmentFamily`, parallel builds, GC, recovery |
| `rizzdb-txn` | `rizzdb-sync`, `rizzdb-core`, `rizzdb-index`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-seg`, `rizzdb-store` | `rizzdb-model`, `rizzdb-seed` | `Engine`, `Txn`, `SnapshotRegistry`, `ConflictTable`, `RowLockTable`, group commit, DDL |
| `rizzdb-exec` | `rizzdb-core`, `rizzdb-funcs`, `rizzdb-sql`, `rizzdb-txn` | `rizzdb-log`, `rizzdb-seed` | Relational algebra, optimizer, vectorized push/pull operators, spill, `EXPLAIN` |
| `rizzdb-query` | `rizzdb-core`, `rizzdb-exec`, `rizzdb-sql`, `rizzdb-txn` | `rizzdb-log`, `rizzdb-model`, `rizzdb-seed` | Public SQL entry, `SqlSession`, `GucStack`, DDL/sequences, `COPY`, `pg_catalog` |
| `rizzdb` | `rizzdb-core`, `rizzdb-log`, `rizzdb-query`, `rizzdb-txn` | *(none)* | Embedded Rust facade & `DatabaseMetrics` (zero server/TLS deps) |
| `rizzdb-server` | `rizzdb`, `rizzdb-core`, `rizzdb-log`, `rizzdb-query`, `rizzdb-txn` | *(none)* | Standalone PostgreSQL v3.0 server, CLI, TLS/SCRAM, HTTP probes/metrics |
| `rizzdb-demo-shop` | `rizzdb` | `rizzdb-server` | Showcase app ([`demo/shop`](../../demo/shop)); links `rizzdb-server` only in integration tests |
| `rizzdb-bench` | `rizzdb`, `rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-model` *(opt `verify`)*, `rizzdb-query`, `rizzdb-txn` | `rizzdb-seed` | Benchmarks, simulator, and allocator/resource oracles |

<details>
<summary>External-dependency allowlists, lock re-export rules & test-feature isolation</summary>

- **External allowlists:** `rizzdb-sync` may depend only on
  `{rizzdb-core, rizzdb-log, loom, shuttle}`; `rizzdb-index` only on
  `{rizzdb-core, rizzdb-funcs, rizzdb-log, rizzdb-sync, rizzdb-wire, roaring, zerocopy, loom}` (plus
  dev `{rizzdb-seed, proptest, rand, rand_chacha}`), never `rizzdb-lsm` or `crc32c`.
- **Layer decoupling:** `rizzdb-sql` reads catalog metadata solely through `CatalogLookup`
  ([ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md)); `rizzdb-funcs` depends
  only on `rizzdb-core` so `rizzdb-index`/`rizzdb-store` evaluate expression keys without
  `rizzdb-sql`/`rizzdb-exec`; `rizzdb-index` reads rows via generic `RowSource`; `rizzdb` never
  depends on `rizzdb-server`.
- **Lock re-exports & `#[doc(hidden)]`
  ([`deps_rules.rs`](../../tools/xtask/src/lint/deps_rules.rs)):** `lock_reexports` requires
  [`rizzdb-txn/src/locks.rs`](../../crates/rizzdb-txn/src/locks.rs) to re-export exactly
  `{BUCKETS, LockClass, LockStats, LockStatsSnapshot, WORK_BOUND, rank}`
  ([ADR-0019](../adr/0019-lock-hold-invariant.md)) and
  [`rizzdb-txn/src/lib.rs`](../../crates/rizzdb-txn/src/lib.rs) to re-export only `WaitHistogram`.
  `hidden_calls` bans `rizzdb-query`/`rizzdb-bench` from naming
  `{Subscription, Published, LockStats, WaitHistogram, Timed, subscribe_at_current}` or calling
  `{with_locks, without_patches, queued_mutations, lock_ranked, lock_std, record_wait, as_request}`
  or non-query `.cancel()`.
- **Test-feature isolation ([`safety_rules.rs`](../../tools/xtask/src/lint/safety_rules.rs)):**
  `tree_features` asserts `cargo tree -e features,no-dev` never activates `testing` or `verify`.
  `testing_gates` / `test_feature_cfgs` require exact `#[cfg(feature = "testing")]` (never
  `any(test, feature = "testing")`) on `pub`/`pub(crate)` `mod testing` / `struct TestHooks`;
  `index_gates` enforces `feature = "testing"` on `rizzdb-index` test helpers; `raw_parts_uses` bans
  `Column::raw_parts_mut` outside tests.

</details>

---

## 2. Two-Tier `#![no_std]` Boundary, Dependencies & `unsafe`

Verified on every push via
`cargo check --no-default-features -p rizzdb-wire -p rizzdb-core -p rizzdb-sql`
([ADR-0117](../adr/0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)):

- **Tier 1 (`rizzdb-wire` — pure `#![no_std]`, zero `alloc`, zero `std`):** Owns zero-copy
  `.run`/`.seg`/WAL headers & frames, `BloomView`/`probes_for`, and MVCC retention kernels
  (`should_keep_version`, `should_keep_compaction_version`). Depends solely on `zerocopy`
  (`default-features = false, features = ["derive"]`); `rizzdb-log`/`rizzdb-lsm`/`rizzdb-index` pass
  hardware `crc32c` callbacks at the boundary.
- **Tier 2 (`rizzdb-core` & `rizzdb-sql` — `#![no_std]` + `alloc`):** `default = ["std"]` and
  `#![cfg_attr(not(feature = "std"), no_std)]` with `extern crate alloc;`. OS/std hooks (`profile`,
  `CountingAlloc<System>`, `QueryAllocScope`, `OnceLock`, `std::io::Write`, `catch_unwind`,
  `thread::panicking`) gate on `#[cfg(feature = "std")]`; IEEE-754 helpers (`trunc`, `fract`,
  `floor`, `ceil`, `round_ties_even`, `pow10`) use pure bit/loop code under `not(feature = "std")`.
- **Audited `unsafe` confinement (`unsafe_words`):** Exactly two production files may contain
  `unsafe`: [`crates/rizzdb-core/src/memory/alloc.rs`](../../crates/rizzdb-core/src/memory/alloc.rs)
  ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)) and
  [`crates/rizzdb-log/src/vfs/io_uring.rs`](../../crates/rizzdb-log/src/vfs/io_uring.rs)
  ([ADR-0123](../adr/0123-closure-scoped-io-uring-iobatch-over-workslabs.md)).

<details>
<summary>Minimal runtime dependencies & workspace lint configuration</summary>

- **Single-authority dependencies
  ([ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md)):** Rust
  `edition = "2024"`, `rust-version = "1.100"`, centralized `[workspace.dependencies]`, zero
  `tokio`/HTTP/`thiserror` (`Display` and `core::error::Error` hand-implemented):
  - **CRC-32C:** `crc-fast` (`features = ["std"]`) solely in `rizzdb-log`.
  - **Timezone data:** `jiff-tzdb` (`1.0`, `#![no_std]`, zero transitive deps) in `rizzdb-core`.
  - **Randomness:** `getrandom = "0.4"` in `rizzdb-log` (`StdVfs::random_u64` and ephemeral
    `SimVfs`); `SimVfs::new(seed)` uses self-contained `xoshiro256++` (`rand`/`rand_chacha` dev-only
    except CSPRNG `SysRng` in `rizzdb-server`).
  - **Linux I/O & server signals:** Linux-only `io-uring = "0.7"` in `rizzdb-log`
    ([ADR-0123](../adr/0123-closure-scoped-io-uring-iobatch-over-workslabs.md)); `signal-hook`
    (`0.3`, `default-features = false`) and Unix `rustix`
    (`["event", "fs", "net", "param", "process"]`) in `rizzdb-server`
    ([ADR-0110](../adr/0110-event-driven-server-runtime-pre-auth.md)).
  - **Optional TLS:** `rustls` + `rustls-pki-types` behind `default = ["tls"]` on `rizzdb-server`
    (`--no-default-features` keeps `TlsConfig` in API and returns `Error::Unsupported` if set).
- **Workspace lints ([`Cargo.toml`](../../Cargo.toml)):** `[workspace.lints.rust]` denies
  `unsafe_code` and `unused_must_use`, warns on `missing_docs`, and registers
  `cfg(loom | shuttle | kani)`. `[workspace.lints.clippy]` denies `all`, `dbg_macro`, `exit`,
  `mem_forget`, `todo`, `undocumented_unsafe_blocks`, `unimplemented`, and `unwrap_used` (plus
  `#![deny(clippy::expect_used)]` on `rizzdb-server`). `[profile.release]` enables
  `overflow-checks = true` for all RizzDB crates (disabled only on third-party `roaring` SIMD
  loops).

</details>

---

## 3. Zero-Copy Binary Layouts & Panic-Free Trust Boundaries

Fixed-size headers, footers, and trailers on untrusted disk or network boundaries are
`#[repr(C, packed)]` structs deriving `zerocopy::{FromBytes, KnownLayout, Immutable, Unaligned}`
with explicit endian types (`LeU32`/`LeU64` for storage; `BeI16`/`BeI32`/`BeI64`/`BeU32` for
`pgwire`) and compile-time `size_of` guards
([ADR-0116](../adr/0116-zerocopy-binary-layouts-and-panic-free-trust.md)):

| Boundary | Structs (`rizzdb-wire`) | Related ADR |
| --- | --- | --- |
| `.run` files | `RunHeaderWire` (32 B), `RunFooterWire` (64 B) | [ADR-0014](../adr/0014-lsm-row-store.md), [ADR-0015](../adr/0015-column-primary-tables.md) |
| Bloom filters | `BloomHeaderWire` (9 B), borrowed `BloomView<'a>` (`&'a [LeU64]`, fixed-point `probes_for`, 0 B alloc) | [ADR-0116](../adr/0116-zerocopy-binary-layouts-and-panic-free-trust.md) |
| `.seg` files | `SegHeaderWire` (8 B), `SegFooterWire` (48 B), `SegBlockTrailerWire` (4 B) | [ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md) |
| WAL segments | `WalSegmentHeaderWire` (28 B), `WalFrameHeaderWire` (16 B) | [ADR-0002](../adr/0002-logical-only-wal.md) |

- **Panic-free lint barrier
  ([ADR-0136](../adr/0136-panic-free-clippy-denials-on-untrusted-boundaries.md)):** `rizzdb-wire`
  (crate-wide), `rizzdb_server::wire::frame::decode`, and `rizzdb_sql::{lexer, parser}` cursor
  methods enforce
  `#[deny(clippy::indexing_slicing, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::arithmetic_side_effects)]`.

---

## 4. Error Architecture, Compact Layout & Exhaustive SQLSTATE

RizzDB uses a three-tier error design with zero string-matched classification and strict stack-size
ceilings ([ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md),
[ADR-0126](../adr/0126-compact-32-byte-error-layout-enum-generated.md)):

| Tier | Types | Contract & Size Ceiling |
| --- | --- | --- |
| **Tier 1 — `Copy` zero-alloc decoders** | `BloomDecodeError` (`wire`), `ColumnTypeMismatch` (`core`), `CodecError`/`ManifestError`/`EditDecodeError`/`ReplayValidationError` (`log`), `Lz4DecodeError`/`FsstDecodeError`/`ForDecodeError`/`TsDecodeError`/`ColumnDecodeError`/`BlockDecodeError` (`lsm`) | `Copy` metadata only; human prose formatted lazily when crossing to `rizzdb_core::Error` (`ManifestError <= 56 B`, `EditDecodeError <= 64 B`) |
| **Tier 2 — Public `rizzdb_core::Error`** | `Error` (`#[non_exhaustive]`, [`error.rs`](../../crates/rizzdb-core/src/error.rs)), `DecodeError::{Corrupt, Error}` ([ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)), typed `TypeAgreementError`/`AgreementError`/`SegmentMonotonicityError` | `Error`, `Result<()>`, `Result<Value>`, `DecodeError <= 32 B`; `ConflictTarget <= 24 B`; `large-error-threshold = 65` in [`clippy.toml`](../../clippy.toml); zero `Result<_, String>` in prod libs |
| **Tier 3 — Exhaustive classifiers** | `Error::sqlstate(&self)`, `Error::recovery_class(&self) -> ErrorRecoveryClass` (`CancelledOrBudget`, `SnapshotOrClosed`, `Io`, `Other`), `QueryErrorKind`, `SchemaErrorKind`, `CancelKind`, `CopyError` | Zero wildcard arms (`rustc` rejects unclassified variants); [`error_rules.rs`](../../tools/xtask/src/lint/error_rules.rs) bans string matching on `Error` fields/messages |

<details>
<summary>Boxed cold variants, zero-alloc prose & SQLSTATE examples</summary>

- **Boxed cold-path variants (keeping `Error <= 32 B`):** `Box<IoError>`, `Box<CorruptedFileError>`
  (`WalCorrupted`/`StorageCorrupted`), `Box<CheckpointCorruptedError>`, `Box<WriteStalledError>`,
  `Box<NotCoveredError>`, `Box<UnsupportedFormatError>`, `Box<ConstraintViolation>`
  (`CheckViolation`/`ForeignKeyViolation`/`RestrictViolation`), plus
  `ConflictTarget::IndexKey::key: Box<Key>` (keeping `Row`/`Key` inline).
- **Zero-alloc small-domain prose:** `InvalidArgumentForLogarithm`,
  `InvalidArgumentForPower { kind: PowerErrorKind }`,
  `StringDataRightTruncation { kind: CharTypeKind, max_len: u32 }`, and
  `QueryCancelled { kind: CancelKind, detail: Option<Box<str>> }` (`Error::cancelled(kind)` via
  `CancelKind::message()`).
- **Typed producers & classifiers:** `Error::InvalidQuery { kind: QueryErrorKind, message }`,
  `Error::InvalidSchema { kind: SchemaErrorKind, message }`, `Error::DependentObjectsStillExist`,
  `Error::NotAnLsmTable { table }`, and `ClientStream::statement_timed_out()`. Key SQLSTATE
  mappings: `SnapshotTooOld -> 72000`, `Closed -> 57P01`, `Io -> 58030`, `*Corrupted -> XX001`,
  `CancelKind::MemoryPressure -> 53200`.
  [`error_rules.rs`](../../tools/xtask/src/lint/error_rules.rs) enforces `result_string_errors`
  (excluding `rizzdb-bench`, [`demo/shop`](../../demo/shop), `src/bin/`, `testing*`, test/kani
  cfgs), `error_string_matching`, and `error_classifier_wildcards`.

</details>

---

## 5. Static Governance, Trait Conformance & Formal Verification

- **Fail-closed AST linting & escape hatches
  ([ADR-0134](../adr/0134-fail-closed-ast-lints-and-allowlisted-escape-hatches.md)):** Every `syn`
  lint in [`tools/xtask/src/lint/`](../../tools/xtask/src/lint/) fails closed on parse errors.
  [`clippy.toml`](../../clippy.toml) bans ambient OS/FS/sleep/process APIs
  (`Path::{exists, try_exists, is_file, is_dir, metadata, symlink_metadata, canonicalize, read_dir}`,
  `File::{options, create_new}`,
  `std::fs::{hard_link, remove_dir, symlink_metadata, set_permissions, exists}`,
  `std::thread::{sleep, park, park_timeout}`, `std::process::Command::new`;
  [ADR-0011](../adr/0011-deterministic-io-and-simulation.md)). `disallowed_allow_attrs` restricts
  production suppressions of `disallowed_methods`/`disallowed_types` to `DISALLOWED_ALLOW_FILES`
  (failing on stale entries); `forbidden_prod_lint_attrs` bans production suppressions of
  `result_large_err`, `unwrap_used`, `todo`, `unimplemented`, `dbg_macro`, and
  `undocumented_unsafe_blocks`. Memory/query gates cover `untracked_struct_collections`,
  `byte_estimator_wildcards`, `budgeted_blob_reads`, `unmetered_decode_calls`, and `query_limits`
  (incl. `MAX_WINDOWS`).
- **Trait conformance & wrapper forwarding
  ([`trait_rules.rs`](../../tools/xtask/src/lint/trait_rules.rs);
  [ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)):** `REGULATED_TRAITS`
  governs 22 core traits (`Vfs`, `Clock`, `Executor`, `EventSink`, `BlobReader`, `Resources`,
  `Charge`, `LockModeOps`, `SegmentDelta`, `SegmentReader`, `SegmentCache`, `SegmentFamily`,
  `DerivedIndexStore`, `DocLenVisitor`, `TableReader`, `ApplySink`, `Gc`, `ReplayTarget`,
  `CatalogView`, `Storage`, `Reader`, `HistoryTarget`), failing CI on missing, stale, or untested
  impls. `FORWARDING_WRAPPERS` verifies 13 delegating wrappers (`CheckedVfs`, `CheckedFile`,
  `CheckedReadFile`, `BudgetedBlobReader`, `SoftResources`, `OnIndexCancelResources`,
  `EnumOverlayResources`, `TxnSpillResources`, `FaultyTable` for `TableReader`/`ApplySink`/`Gc`,
  `CatalogStorage`, `CatalogReader`) forward every trait method (including defaulted methods) unless
  exempted.
- **Offline `cargo-kani` CBMC formal verification
  ([`scripts/check-kani.py`](../../scripts/check-kani.py);
  [ADR-0118](../adr/0118-offline-cargo-kani-formal-verification-scope-and.md)):** Pinned
  `kani-verifier 0.69.0` runs nightly over `#[cfg(kani)] mod verify_kani;` embedded in 8 production
  crates (harnesses never contain `loom_`):

| Domain | Crates | Verified Properties |
| --- | --- | --- |
| **Wire & codec decoders** | `rizzdb-wire`, `rizzdb-lsm`, `rizzdb-server` | `.run`/`.seg`/WAL/Roaring/`BloomView` panic-freedom + 0 FN; column bit-packing, `Zone::may_match` 0 FN, `ForHdr`, `Delta2`/`FloatXor`, safe LZ4; `pgwire` framing, `constant_time_eq`, Base64, X.509 DER OID |
| **Boundary & overflow math** | `rizzdb-exec`, `rizzdb-index` | `WindowFrame`/`IntBound`, `LAG`/`LEAD` clamping, ring buffers, `PreAggJoin`/`TopN` limits; FTS `WAND` bounds & BM25 monotonicity |
| **Values, keys & ordering** | `rizzdb-core` | `Value`/`SqlSetKey`/`ArrayVal` `Eq`/`Ord`/`Hash`; float/int/NUL-escaped text key codecs, `Key::succ`, `KeyRange`, Gregorian `Date`/`TimestampMicros`, PG OID & lossless-cast invariants |
| **Accounting, slabs & rollback** | `rizzdb-core`, `rizzdb-query` | `TrackedVec`/`MemoryManager` conservation, `SpeculativeGuard`, 4-state `GucStack` savepoint restore; unbounded induction over `ArbitratorAccounting` ([ADR-0121](../adr/0121-dynamic-physical-slab-memoryarbitrator-and-cache.md)) & `SlabSlotBitmap` ([ADR-0122](../adr/0122-sizeclassslabcache-and-unified-blockcache.md)) |
| **Storage & MVCC kernels** | `rizzdb-wire`, `rizzdb-log` | `should_keep_version`, `should_keep_compaction_version`; manifest `ComponentEdit::apply` monotonicity & format-gate classification ([ADR-0036](../adr/0036-manifest-edit-log.md)) |

- **Runtime oracles:** Dynamic oracles — Type & Value Agreement (`check_type_agreement`,
  `type-oracle` `Column::push`), Hard-Cap Resource Oracle
  ([`crates/rizzdb-bench/tests/resource/`](../../crates/rizzdb-bench/tests/resource/) under
  `CountingAlloc`), and `N`-vs-`4N` Allocator Drift & OOM Oracles — are specified in
  [testing.md](testing.md).
