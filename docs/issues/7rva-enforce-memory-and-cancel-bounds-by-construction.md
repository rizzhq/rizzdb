---
id: ISS-7rva
title: "Enforce memory and cancel bounds by construction via BoundedDecodeSink, ExecCtx, and EnsureCooperative"
status: planned
priority: P1
milestone: MS-0029
depends: []
created: 2026-12-13
---

# ISS-7rva — Enforce memory and cancel bounds by construction via BoundedDecodeSink, ExecCtx, and EnsureCooperative

## Goal

Nearly every Red-Team round in `MS-0028` uncovered another opt-in allocation or scan loop that
forgot to check `QueryMemoryPool`, `MAX_DECOMPRESSED_BYTES`, or `CancelToken` (e.g., Format-2
`JsonShredded` expansion, `DictText` gather, DML/FK/facet scans, PK point/IN-list fast paths,
`TopK` guard).

Move resource accounting and cancellation from opt-in discipline to construction-time invariants:

- **`rizzdb-lsm`:** Introduce a `BoundedDecodeSink` that all column/row decoders (`Fsst`,
  `DictText`, `JsonShredded`, etc.) write through so `MAX_DECOMPRESSED_BYTES` is checked before
  allocation regardless of codec or call site (`decode_range`, `gather`, `check_all`).
- **`rizzdb-query`:** Thread an explicit `ExecCtx` (`QueryMemoryPool` + `CancelToken`) through
  operators and expression evaluation, add checked container helpers (`VecAllocExt` /
  `HashTableAllocExt` style from `refs/datafusion/datafusion/execution/src/memory_pool/mod.rs`),
  and add an `EnsureCooperative` physical-plan pass
  (`refs/datafusion/datafusion/physical-optimizer/src/ensure_coop.rs`) that automatically wraps
  non-cooperative plan subtrees with batch-boundary cancellation checks.
- Audit remaining thread-local budget/cancel plumbing and retire implicit globals wherever
  `ExecCtx` replaces them.
