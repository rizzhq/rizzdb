# ADR-0080 — Explicit query context, one memory-reservation interface and byte-capped batches

- **Status:** accepted
- **Created:** 2026-12-15
- **Related:** [ADR-0009](0009-own-batch-type-arrow-later.md), [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0078](0078-physical-execution-is-push-pipelines-of-sources.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

## Context

[Query Execution](../internals/query-execution.md) introduced `ExecCtx` inside `rizzdb-query` and kept thread-locals as the bridge between
crates. That bridge is still how most code finds its budget and cancel state: `CURRENT` and
`CONTROL`, a cancel hook, process-wide memory hooks, the statement time, a catalog snapshot.
About 143 `check_cancel` calls, 56 `charge_checked` calls, 60 `BudgetGuard::new` sites and 98
`reserve` calls are placed by hand, and many charge memory after it is allocated. Batches are
capped in three unrelated ways (256 rows first, 256 KiB, 8192 stream rows). Tree depth is
bounded by frontend limits ([SQL & Type System](../internals/sql-and-types.md)); a tree a rewrite builds later has no check. A
thread-local context also cannot follow a pipeline onto worker threads ([ADR-0078](0078-physical-execution-is-push-pipelines-of-sources.md)).

## Decision

**`QueryCtx`.** One value per statement execution, created by the entry point of `rizzdb-exec`
([ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)) and passed by reference to every optimizer stage, source, transform, sink and
storage call. It is `Sync`. It holds:

- the memory account of the statement (child of the connection and engine pools);
- the cancel state: atomic flag, deadline read from the `Clock` seam ([ADR-0011](0011-deterministic-io-and-simulation.md)), disconnect
  hook, latched reason;
- the limits table ([SQL & Type System](../internals/sql-and-types.md)) and per-statement settings;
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
merge, sort); the plan checker's cooperative pass of [Query Execution](../internals/query-execution.md) is replaced by this rule.

**Depth.** Plan and expression trees keep their children private and are walked only through one
visitor (`visit`, `rewrite`) that counts depth against `Limit::TreeDepth` and returns the
limit error. `Drop` of deep trees is iterative. A rewrite therefore cannot build or walk a tree
that overflows the stack, whatever the frontend admitted.

## Alternatives considered

- **Keep thread-locals and add scoped inheritance for worker threads:** every spawn site must
  copy the state by hand, and tests under the deterministic executor cannot see who reads it.
- **A tracking global allocator:** rejected in [Query Execution](../internals/query-execution.md) for the same reasons.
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
