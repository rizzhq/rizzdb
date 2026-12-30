---
id: ADR-0126
title: "Compact 32-byte Error layout, enum-generated small-domain messages, and Result size gates"
status: accepted
created: 2026-12-30
issues: [IS-sng6, IS-ejsn]
---

# ADR-0126 — Compact 32-byte Error layout, enum-generated small-domain messages, and Result size gates

## Context

`rizzdb_core::Error` is returned on almost every hot-path operation (`Result<Value, Error>`,
`Result<(), Error>`, `DecodeError`). While `Value` (`24 B`, `ADR-0104`) and `Key` (`24 B`) had
explicit size guards, `Error` had none and had grown to `72 B` because ten cold-path multi-field
variants (`Io`, `WalCorrupted`, `CheckpointCorrupted`, `StorageCorrupted`, `WriteStalled`,
`NotCovered`, `UnsupportedFormat`, `CheckViolation`, `ForeignKeyViolation`, `RestrictViolation`)
and `ConflictTarget::IndexKey` embedded multiple owned `String`s or inline `Key`s directly in the
enum. Simultaneously, four small-domain variants (`InvalidArgumentForLogarithm`,
`InvalidArgumentForPower`, `StringDataRightTruncation`, `QueryCancelled`) allocated heap `String`s
for fixed PostgreSQL prose instead of generating messages from typed enums.

## Decision

1. **Box cold-path multi-field `Error` payloads and `ConflictTarget::IndexKey::key`:**
   - Replace inline multi-field structs on the ten cold-path variants with `Box<IoError>`,
     `Box<CorruptedFileError>`, `Box<CheckpointCorruptedError>`, `Box<WriteStalledError>`,
     `Box<NotCoveredError>`, `Box<UnsupportedFormatError>`, and `Box<ConstraintViolation>`, with
     ergonomic `Error::io(...)`, `Error::wal_corrupted(...)`, etc. constructors.
   - Box `ConflictTarget::IndexKey::key: Box<Key>` while keeping `ConflictTarget::Row(RowId)` and
     `ConflictTarget::Key(Key)` inline and zero-allocation (`size_of::<ConflictTarget>() == 24`).
   - This reduces `size_of::<Error>()`, `size_of::<Result<()>>()`, `size_of::<Result<Value>>()`,
     and `size_of::<DecodeError>()` from `72 B` to `32 B` (reusing `Error`'s tag niche).
2. **Generate prose from enums for small-domain errors:**
   - `Error::InvalidArgumentForLogarithm` becomes a unit variant; `Error::InvalidArgumentForPower`
     carries `PowerErrorKind` (`NegativeSqrt`, `ZeroToNegativePower`, `NegativeToNonIntegerPower`);
     `Error::StringDataRightTruncation` carries `{ kind: CharTypeKind, max_len: u32 }`.
   - `Error::QueryCancelled` carries `{ kind: CancelKind, detail: Option<Box<str>> }`, with
     `CancelKind::message()` as the single authority for canonical cancellation text and
     zero-allocation `Error::cancelled(kind)` for the common case.
3. **Permanent size and prose-matching enforcement:**
   - Compile-time `const _: () = assert!(...)` guards in `crates/rizzdb-core/src/error.rs` lock
     `ConflictTarget <= 24 B` and `Error`, `Result<()>`, `Result<Value>`, `DecodeError <= 32 B` on
     64-bit targets; `crates/rizzdb-log/src/manifest/error.rs` locks `ManifestError <= 56 B` and
     `EditDecodeError <= 64 B` (staying `Copy` for Kani).
   - `clippy.toml` sets `large-error-threshold = 65` (one 64-byte cache line; denied via workspace
     `clippy::all`), preventing any `Result<_, E>` across the workspace from silently growing
     past 64 bytes (`TypeAgreementError` and `SimFailure` return paths are boxed accordingly).
   - `cargo xtask check-disallowed` (`error_string_matching`) tracks both `QueryCancelled::detail`
     and boxed payload fields (`io.message`, `c.reason`) so boxing creates no loophole in `ADR-0125`.

## Alternatives considered

- **Outer-boxed `pub struct Error(Box<ErrorKind>)` (8 B, like TiKV's `codec::Error`):** Breaks
  direct enum matching at ~4,500 call sites and forces a heap allocation even on hot-path
  `RowNotFound`, `DuplicateKey`, `DivisionByZero`, and `WriteConflict` returns.
- **Replacing all single-`String` variants with `Box<str>` (24 B `Error`):** Still yields a `32 B`
  `Result<Value, Error>` (since `Value` is `24 B`) while churning hundreds of `InvalidQuery` and
  single-`String` call sites without reducing hot expression-eval stack footprint.

## Consequences

- Every `Result<T, Error>` across the engine drops by 40 bytes on the stack, including the hot `Ok`
  path, and small-domain math/truncation/cancellation errors perform zero heap allocations.
- Any future `Error` variant exceeding `24 B` of payload (total `32 B`) fails `rizzdb-core`
  compilation immediately, and any workspace `Result` error exceeding `64 B` fails `clippy`.

## References

- `refs/datafusion/datafusion/common/src/error.rs` (boxed cold variants and `assert_eq!(size_of::<DataFusionError>(), 40)`)
- `refs/datafusion/clippy.toml` (`large-error-threshold` workspace clippy gate)
- `refs/turso/core/vdbe/insn.rs` (`assert!(size_of::<LimboError>() <= 40)`)
- `refs/tikv/components/codec/src/error.rs` (compile-time `const_assert!` on `size_of::<Result<()>>()`)

## Amendments

### 2026-12-30, IS-ejsn

Because `rizzdb_core::Error` is `#[non_exhaustive]` for downstream crates, error classifiers
defined outside `rizzdb-core` (`sqlstate`, `classify_verify_err`, `classify_segment_load_err`)
previously required wildcard arms (`_ => "XX000"`, `e => Corruption(e)`), allowing new variants to
silently fall through. Moved single-authority exhaustive classification onto `rizzdb_core::Error`
itself (`Error::sqlstate(&self)` and `Error::recovery_class(&self) -> ErrorRecoveryClass`) where
`rustc` enforces exhaustiveness with zero wildcards (also mapping `SnapshotTooOld` to `72000`,
`Closed` to `57P01`, `Io` to `58030`, and corruption variants to `XX001`), and added
`error_classifier_wildcards` in `tools/xtask/src/lint/error_rules.rs` to reject wildcard/catch-all
arms in `sqlstate`, `recovery_class`, and `classify_*_err`/`*_error` functions.
