# ADR-0080 — Explicit query context, one memory-reservation interface and byte-capped batches

- **Status:** accepted
- **Created:** 2026-12-15
- **Amends:** [ADR-0009](0009-own-batch-type-arrow-later.md), [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md), [ADR-0066](0066-frontend-query-limits-table-and-iterative.md), [ADR-0078](0078-physical-execution-is-push-pipelines-of-sources.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)
- **Amended by:** [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md), [ADR-0108](0108-bounded-cte-dag-streaming-spilling-window-and.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md), [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)
- **Related:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0085](0085-resource-oracle-generated-statements-under-a.md)

## Context

[ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md) introduced `ExecCtx` inside `rizzdb-query` and kept thread-locals as the bridge between
crates. That bridge is still how most code finds its budget and cancel state: `CURRENT` and
`CONTROL`, a cancel hook, process-wide memory hooks, the statement time, a catalog snapshot.
About 143 `check_cancel` calls, 56 `charge_checked` calls, 60 `BudgetGuard::new` sites and 98
`reserve` calls are placed by hand, and many charge memory after it is allocated. Batches are
capped in three unrelated ways (256 rows first, 256 KiB, 8192 stream rows). Tree depth is
bounded by frontend limits ([ADR-0066](0066-frontend-query-limits-table-and-iterative.md)); a tree a rewrite builds later has no check. A
thread-local context also cannot follow a pipeline onto worker threads ([ADR-0078](0078-physical-execution-is-push-pipelines-of-sources.md)).

## Decision

**`QueryCtx`.** One value per statement execution, created by the entry point of `rizzdb-exec`
([ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)) and passed by reference to every optimizer stage, source, transform, sink and
storage call. It is `Sync`. It holds:

- the memory account of the statement (child of the connection and engine pools);
- the cancel state: atomic flag, deadline read from the `Clock` seam ([ADR-0011](0011-deterministic-io-and-simulation.md)), disconnect
  hook, latched reason;
- the limits table ([ADR-0066](0066-frontend-query-limits-table-and-iterative.md)) and per-statement settings;
- the statement time and the catalog snapshot;
- trace and counters.

Crates below `rizzdb-exec` (`rizzdb-lsm`, `rizzdb-index`, `rizzdb-txn`) see it through a small
trait in `rizzdb-core` (`reserve`, `check_cancel`), so they do not depend on the query crate.
No thread-local, `OnceLock` hook or global carries per-statement state. A lint in `tools/xtask`
rejects `thread_local!` in the execution and storage crates outside an allowlist.

**Memory reservation.** One interface, used before the memory is allocated:

- `ctx.reserve(bytes) -> Result<Reservation>`; `Reservation::grow(bytes)`, `try_grow(bytes)`,
  `shrink(bytes)`; dropping a reservation returns its bytes.
- A sink with growing state (aggregate, join build, sort, distinct, top-K) holds one
  reservation and calls `try_grow` before it grows. On refusal it spills when it has a spill
  implementation and otherwise returns the memory error. The call sites do not
  change when spill arrives.
- Containers of operator state are wrappers that own a reservation; raw `Vec::reserve` and
  `HashMap` growth in `ops` are rejected by the lint.

**Batches.** A `Batch` is created only through the context (`ctx.batch_builder()`), which caps
it at 8192 rows and 256 KiB of value bytes, whichever comes first, and attaches a reservation
that lives as long as the batch. One oversized value makes a batch of one row. Sources size the
first batch of a statement at 256 rows so point reads stay cheap.

**Cancellation.** The pipeline driver checks the context at every batch handover. An operator
checks only inside a loop that can run longer than one batch without a handover (hash build,
merge, sort); the plan checker's cooperative pass of [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md) is replaced by this rule.

**Depth.** Plan and expression trees keep their children private and are walked only through one
visitor (`visit`, `rewrite`) that counts depth against `Limit::TreeDepth` and returns the
limit error. `Drop` of deep trees is iterative. A rewrite therefore cannot build or walk a tree
that overflows the stack, whatever the frontend admitted.

## Alternatives considered

- **Keep thread-locals and add scoped inheritance for worker threads:** every spawn site must
  copy the state by hand, and tests under the deterministic executor cannot see who reads it.
- **A tracking global allocator:** rejected in [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md) for the same reasons.
- **Charge batches when they reach a sink:** a transform chain can hold several batches that
  nobody has charged; charging at creation bounds them by construction.
- **A runtime stack probe instead of a depth counter:** platform-dependent and not
  reproducible in simulation.

## Consequences

- Resource oracles can assert a per-statement bound from one account.
- Removing the legacy execution routes removes the thread-local budget and cancel plumbing;
  `ExecCtx` becomes `QueryCtx`.
- Operator spill plugs in behind `try_grow` without touching operators' callers.
- A byte-capped batch makes per-batch overhead visible for wide rows; the 256 KiB cap is a
  constant to revisit against query baselines.

## Amendments

### 2026-12-15

The trait below the engine is `rizzdb_core::ctx::Resources` (`check_cancel`, `reserve`,
`release`, `metered`, `statement_micros`), with `Reservation` (`new`, `capped`, `grow`,
`shrink`; returns its bytes on drop) and `Unmetered` for constant folding and tests. The scalar
functions and the regex engine (`rizzdb_exec::funcs`) take `&dyn Resources`; the old engine
passes an adapter over its thread-local budget until the switch deletes it. The statement time
is part of the trait, so `now()` reads no thread-local in the new engine.

### 2026-12-16

The thread-local budget, cancel and statement-time state and the core cancel hook are deleted;
the statement reaches storage through the transaction instead:

- **The statement.** `rizzdb_query::Statement` (`Send + Sync`, shared in an `Arc`) holds the
  memory account, deadline, cancel flag, disconnect check, latched reason, statement time and
  the plans a caller collects (query stats, `EXPLAIN ANALYZE`). It implements `Resources`.
  Entry points take it (`execute_sql_with`, `PreparedSql::execute_with`) or create an unmetered
  one; `finish` reports a cancellation or memory refusal that storage swallowed, and `keep`
  moves the bytes of a result the caller holds into a `MemoryReservation`.
- **Through the transaction.** `Txn::enter_statement` installs a `SharedResources` (an
  optional `Arc<dyn Resources>`) until the returned guard drops; `Txn::statement` reads it.
  `rizzdb-txn`, `rizzdb-lsm` and `rizzdb-index` poll it and charge whole-range buffers to it
  (`ReadBudget::new(txn.statement())`) instead of a process-wide hook. A storage `LIKE` filter
  carries the statement, so matching a long value stays cancellable.
- **`QueryCtx::over(statement)`** delegates cancellation, reservations and the statement time
  to the entered statement; its own limit only narrows them.
- **Lint.** `cargo xtask check-disallowed` rejects `thread_local!` outside test and `testing`
  code in the execution and storage crates unless a `// thread-local:` marker says why it
  holds no per-statement state. What remains are caches, properties of a thread (worker pool,
  engine gates) and opt-in diagnostic counters (`rizzdb_core::profile`, scan stats, ordered
  entries asked), which never change a result; the counters are not moved into the context.

### 2026-12-18

Blocking operators (sort, hash aggregate, `DISTINCT`/`UNION`, and hash join) now spill behind
`Reservation::try_grow` (which calls `Resources::try_reserve` without latching
`MemoryBudgetExceeded` on the statement) instead of failing when their state exceeds the query
memory budget:

- **VFS-backed spill files ([ADR-0011](0011-deterministic-io-and-simulation.md)).** `Txn::create_spill_file` / `Storage::create_spill_file`
  allocate private `query-spill-<16hex>-<8hex>.tmp` files on the engine's `Vfs`. Rows are encoded
  with `rizzdb_log::codec::{put_row, get_row}` into CRC-32C-checked framed chunks and streamed
  back one chunk at a time. `Drop for SpillFile` deletes the file on completion, early `LIMIT`,
  cancellation, or error; recovery sweeps any leftover `query-spill-*.tmp` files alongside
  `txn-spill-*.tmp` (`is_query_spill_name`).
- **Four spilling operators.** In-memory fast paths stay unchanged when state fits in the budget.
  On `try_grow` refusal: sort flushes sorted runs and runs bounded fan-in K-way stable merges;
  `DISTINCT`/`UNION` hash-partition emitted keys and remaining candidates (with recursive
  re-partitioning and external sort-distinct fallback); `HashAggregate` (now streaming via
  `Aggregate::fold -> Iterator`) spills partial `AggState`s and remaining rows by group-key hash
  (with external sort-deduplication fallback for ungrouped/single-group `DISTINCT` aggregates);
  and hash join runs Grace/partitioned hash join with recursive re-partitioning and chunked
  block-nested-loop fallback for skewed single-key or cross-join partitions.

### 2026-12-17 — [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)

Backs `QueryMemoryPool` (`MemoryClass::Query`) with the engine-wide `MemoryManager` ceiling and cache-reclamation hook.

### 2026-12-23 — [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md)

Routes `query-spill-*.tmp` (`SpillFile` / `SpillReader`) reads through the shared bounded `FilePool`.

### 2026-12-23 — [ADR-0108](0108-bounded-cte-dag-streaming-spilling-window-and.md)

Extends VFS-backed disk spilling and RAII `SpillableBatchIter` reservation lifetimes to `CteSpool`, `Window`, and `INTERSECT`/`EXCEPT`.

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Adds lock-free `Resources` allocator hooks, lock-free `Statement` atomics, `Tracked*` containers, and mandatory `QueryMemoryPool::from_manager` wiring.

### 2026-12-30 — [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)

Adds `Resources::time_zone(&self) -> &TimeZone` for explicit session-timezone propagation without thread-locals.

### 2026-12-30 — [ADR-0130](0130-user-defined-enum-types-storage-ordering-oids.md)

Adds `Resources::enum_def(&self, EnumTypeId)` for transaction-visible enum label resolution without global state.
