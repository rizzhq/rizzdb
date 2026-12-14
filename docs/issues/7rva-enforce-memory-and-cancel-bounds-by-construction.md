---
id: ISS-7rva
title: "Enforce memory and cancel bounds by construction via BoundedDecodeSink, ExecCtx, and EnsureCooperative"
status: done
priority: P1
milestone: MS-0029
depends: []
created: 2026-12-13
closed: 2026-12-13
adrs: [ADR-0064]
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

## Behavior

1. **`rizzdb-lsm::decode_sink` (`BoundedDecodeSink`, `BoundedByteSink`, `BoundedColumnSink`):**
   - `BoundedDecodeSink` tracks decoded/expanded bytes against a hard limit (defaulting to
     `lz4::MAX_DECOMPRESSED_BYTES`) and checks capacity **before** allocation.
   - `FsstTable::decompress_bounded` enforces the remaining budget before resizing `scratch` or
     writing past the ceiling, preventing a single crafted FSST payload from pre-allocating
     `src.len() * 8` bytes beyond `MAX_DECOMPRESSED_BYTES`.
   - Every variable-length column decode, gather, dictionary build, text-predicate scan,
     `JsonShredded` reconstruction, `check_all` validation, and Format-3/4 row/index block
     expansion (`run/block.rs`) writes through `BoundedDecodeSink` / `BoundedByteSink` /
     `BoundedColumnSink` instead of ad-hoc manual `decompressed_bytes` counters.
   - `ValueChunk::get`, `ValueChunk::dict_entry`, and `ValueChunk::push_value` (including
     `Data::Plain` in `decode_range`) enforce `MAX_DECOMPRESSED_BYTES` by construction.
2. **`rizzdb-query` (`ExecCtx`, `CancelToken`, `VecAllocExt`, `HashMapAllocExt`):**
   - `ExecCtx` explicitly carries the active query memory meter (`QueryMemoryPool` handle +
     per-query accounting) and cooperative `CancelToken` (deadline, atomic cancel flag,
     optional disconnect hook, latched reason).
   - `BudgetGuard` binds to an `ExecCtx` meter handle (`ctx.budget_guard()`) rather than reading
     implicit thread-locals on every reserve/release.
   - Checked container extension traits (`VecAllocExt`, `HashMapAllocExt`) reserve memory against
     a `BudgetGuard` before growing operator buffers, used by `TopKOp`, `SortOp`, and
     `sql/fts_pushdown.rs`.
   - `ExecCtx` is threaded explicitly through `Operator`s, `exec.rs` (`run_counted`,
     `run_each_with_ctx`, `scan`, `drain_operator`, `execute_with_ctx`, `run_with_ctx`),
     `aggregate.rs` (`Aggregator`), `join.rs`, `sql/fts_pushdown.rs`, and `sql/mod.rs`. The
     thread-local `FETCHED` counter in `exec.rs` is retired (replaced by `ExecCtx::rows_fetched()`);
     `CURRENT` and `CONTROL` thread-locals remain only as the crate-boundary compatibility bridge
     for `QueryMemoryPool::run` / `with_query_control` (including legacy row-eval helpers in
     `sql/expr_eval.rs` ahead of its split in `ISS-9b60`).
3. **`EnsureCooperative` physical-plan pass (`CooperativeOp`, `CooperativeInput`):**
   - Physical plan/operator nodes declare `SchedulingType` (`Cooperative` | `NonCooperative`)
     and `EvaluationType` (`Lazy` | `Eager`).
   - `EnsureCooperative::optimize` walks physical plans down-up and wraps every non-cooperative
     leaf or eager boundary not already under a cooperative ancestor (without an intervening
     eager barrier) in a `CooperativeExec` wrapper. The pass is idempotent (no double-wrapping).
   - `CooperativeOp` and `CooperativeInput` check `ctx.check_cancel()?` at every batch boundary
     so any operator executed through the pipeline yields cooperatively to cancellation/timeout
     by construction.

## Tests

- `rizzdb-lsm`:
  - Unit tests for `BoundedDecodeSink`, `BoundedByteSink`, `BoundedColumnSink`, and
    `FsstTable::decompress_bounded` verifying pre-allocation rejection before exceeding custom
    small limits and `MAX_DECOMPRESSED_BYTES`.
  - Regression coverage in `encoding/tests/codecs_and_json.rs` verifying `Plain` `decode_range`,
    `gather`, `select_text_candidates`, `DictText`, `Fsst`, and `JsonShredded` cannot bypass
    bounds.
  - Existing decompression-bomb tests in `encoding/tests/codecs_and_json.rs` and `run/block.rs`
    continue to pass unchanged.
- `rizzdb-query`:
  - Unit tests for `ExecCtx`, `CancelToken`, `VecAllocExt`, and `HashMapAllocExt` verifying
    pre-allocation budget rejection, zero pool leakage on drop/error, and cancellation latching.
  - Unit tests for `EnsureCooperative` verifying selective wrapping of non-cooperative leaves
    and eager boundaries (`Sort`/`Aggregate`/`Join`), idempotency across repeated passes, and
    runtime cancellation of a deliberately non-cooperative mock `Operator` wrapped by
    `EnsureCooperative`.
  - Full `scripts/check-closeout.py --pre-push` plus `--differentials`.

## Outcome

- **`rizzdb-lsm`:** Added `crates/rizzdb-lsm/src/decode_sink.rs` (`BoundedDecodeSink`,
  `BoundedByteSink`, `BoundedColumnSink`) and `FsstTable::decompress_bounded` (closing the
  pre-check `src.len() * 8` scratch over-allocation). Replaced all manual `MAX_DECOMPRESSED_BYTES`
  counters across `encoding/{decode,select,mod}.rs` and `run/block.rs` (including closing the
  previously unchecked `Data::Plain` `push_value` path and clamping `run/block.rs` pre-allocation
  hints). Updated `tools/xtask/src/lint.rs` to allow `decode_sink.rs` alongside
  `encoding/{decode,select}.rs` for `Column::raw_parts_mut`.
- **`rizzdb-query`:** Added explicit `ExecCtx`, `ExecCtxGuard`, `CancelToken`, `VecAllocExt`, and
  `HashMapAllocExt` in `budget.rs`, binding `BudgetGuard` directly to `ExecCtx`'s meter and cancel
  token without thread-local lookups on hot paths; retired `exec.rs`'s thread-local `FETCHED`
  counter. Added `crates/rizzdb-query/src/coop.rs` (`EnsureCooperative`, `CooperativeOp`,
  `CooperativeInput`, `PlanProperties`, `SchedulingType`, `EvaluationType`) and wrapped every
  pipeline `Input` and `Operator` in `exec.rs`; added missing cancel checks on `OrderedIndexIn`
  and `try_exec_fast_path`.
- **Verification:** `scripts/check-closeout.py --pre-push` passed 8/8 steps (1540/1540 `ci`
  nextest tests); `scripts/check-closeout.py --differentials` passed 356/356 release differential
  tests.

