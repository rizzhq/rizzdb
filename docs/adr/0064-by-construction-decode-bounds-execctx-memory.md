---
id: ADR-0064
title: "By-construction decode bounds, ExecCtx memory/cancel plumbing, and EnsureCooperative"
status: accepted
created: 2026-12-14
issues: [ISS-7rva, ISS-0wfc]
---

# ADR-0064 — By-construction decode bounds, ExecCtx memory/cancel plumbing, and EnsureCooperative

## Context

Repeated audits surfaced opt-in allocation sites and scan loops across `rizzdb-lsm` and
`rizzdb-query` that forgot to check `MAX_DECOMPRESSED_BYTES`, `QueryMemoryPool`, or cooperative
query cancellation (such as `JsonShredded` reconstruction, `DictText` gathers, `Data::Plain`
slices, `Fsst` pre-sizing, and eager pipeline boundaries). Relying on manual per-call-site counters
and implicit thread-locals made every new codec or operator an easy place to introduce OOM or
uninterruptible CPU hangs.

## Decision

Move storage decode bounds, query memory accounting, and cooperative cancellation from opt-in
discipline to construction-time invariants across `rizzdb-lsm` and `rizzdb-query`:

1. **`BoundedDecodeSink` in `rizzdb-lsm` (`decode_sink.rs`):**
   - `BoundedDecodeSink`, `BoundedByteSink`, and `BoundedColumnSink` enforce
     `MAX_DECOMPRESSED_BYTES` (64 MiB by default) **before** allocating or growing output buffers.
   - `FsstTable::decompress_bounded` checks remaining sink capacity before resizing scratch
     buffers, eliminating `src.len() * 8` pre-allocation bombs.
   - All variable-length column decode, gather, dictionary build, text-predicate scan,
     `JsonShredded` reconstruction, validation, and Format-3/4 block expansion paths route through
     the bounded sinks (`tools/xtask` restricts raw column buffer mutation to `decode_sink.rs` and
     the codec modules).
2. **Explicit `ExecCtx` and checked containers in `rizzdb-query` (`budget.rs`):**
   - `ExecCtx` explicitly carries the active `QueryMemoryPool` meter and cooperative `CancelToken`
     (deadline, atomic cancel flag, optional disconnect hook, latched reason), retiring implicit
     thread-local hot-path lookups (`FETCHED` removed; thread-locals retained only as the
     crate-boundary compatibility bridge for `QueryMemoryPool::run` / `with_query_control`).
   - `BudgetGuard` binds directly to `ExecCtx`'s meter; `VecAllocExt` and `HashMapAllocExt`
     reserve capacity against a `BudgetGuard` before growing operator buffers (`TopKOp`, `SortOp`,
     `fts_pushdown`, etc.).
3. **`EnsureCooperative` physical-plan pass (`coop.rs`):**
   - Operators and inputs declare `SchedulingType::{Cooperative, NonCooperative}` and
     `EvaluationType::{Lazy, Eager}`.
   - `EnsureCooperative::optimize` walks physical plans down-up (idempotently) and wraps every
     non-cooperative leaf or eager boundary not already under a cooperative ancestor in
     `CooperativeOp` / `CooperativeInput`, polling `ctx.check_cancel()?` at every batch boundary.

## Alternatives considered

- **Keep manual byte counters and ad-hoc `check_cancel()` calls with lints only:** Still requires
  every codec/operator author to get pre-allocation arithmetic and eager-barrier placement right by
  hand and fails silently when a new path omits the check.
- **Global custom Rust `#[global_allocator]` tracking per-thread bytes:** Couples memory limits to
  process-wide allocator state, complicates multi-tenant isolation and `loom`/`shuttle` testing,
  and cannot distinguish temporary storage/cache allocations from query operator state.

## Consequences

- New `rizzdb-lsm` decoders automatically inherit pre-allocation `MAX_DECOMPRESSED_BYTES`
  protection by accepting a `BoundedDecodeSink` / `BoundedColumnSink`.
- Pipeline operators in `rizzdb-query` receive `ExecCtx` directly and yield to cancellation at
  every batch boundary without manual polling inside leaf scans.
- Legacy SQL row-evaluation paths outside the `Operator` pipeline (`expr_eval`, `subquery`,
  `rizzdb-txn` scans) still rely on the `ExecCtx::enter` thread-local bridge and
  `rizzdb_core::check_query_cancel()` until migrated to streaming operators.

## Amendments

### 2026-12-14, ISS-0wfc

Buffers that `rizzdb-txn` fills for a whole key or index range now count against the running
query's `QueryMemoryPool` through a crate-boundary bridge, mirroring the cancellation hook:

- `rizzdb_core::query_memory` defines `QueryMemoryHooks` (`reserve`, `try_reserve`, `release`),
  installed once per process by `rizzdb-query` (`QueryMemoryPool::new`, `ExecCtx::new`); each
  hook acts on the meter of the query entered on the calling thread and is a no-op without one.
- `rizzdb_core::ReadBudget` is the RAII handle a lower layer holds while it fills a buffer:
  `grow` polls `check_query_cancel()` and charges (failing with `MemoryBudgetExceeded`),
  `try_grow` charges only if the pool has room and a fixed cap allows (for walks that can fall
  back to another plan), and drop refunds, so the caller's own charge of the finished buffer is
  not counted twice.
- The byte estimators (`value_bytes`, `columns_bytes`, `batch_bytes`) live in
  `rizzdb_core::query_memory`; `rizzdb-query`'s budget module delegates to them.
- PK range reads (`scan_range*`, `key_read`, `pk_extreme`), ordered-index reads (`index_read`,
  `index_read_rev`, `index_read_row_ids`, keep/tie loops), and the projected row fetch
  (`fetch_from_store`, now chunked by the work batch) poll cancellation per chunk and hold a
  `ReadBudget`; ordered-index walks give up (`None`) when their tie group outgrows the pool or
  64 MiB.

This is a bridge for the `Vec`-returning `Txn` read API; streaming cursors that are bounded
inside `next_batch()` replace it where the query layer pulls chunks itself.
