# ADR-0078 — Physical execution is push pipelines of sources, transforms and sinks

- **Status:** accepted
- **Created:** 2026-12-15
- **Amended by:** [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)
- **Related:** [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md), [ADR-0112](0112-pull-based-resumable-portals-and-embedded-facade.md)

## Context

The unified physical operator tree needs one execution interface. Previously three operators
pulled (`Operator::next_batch`), while joins and streams pushed batches into closures. The
interface must allow parallel pipeline execution across threads without a second rewrite of
every operator, and must not cost single-thread speed.

A prototype implementing scan, filter, hash aggregate, and hash join in both models over the
same kernels measured bench-host medians across 13 queries over 1 000 000 rows:

- Push ÷ pull on one thread is 0.987–1.004 over the engine's scan, on a column and a row table.
- The push pipeline on 2 threads, with unchanged operators, takes 0.53–0.65 of the one-thread
  time for scans, filters and low-cardinality aggregates (the host has 2 physical cores).
- Per-thread aggregate states merged serially do not scale for 100 000 groups (25.4 → 23.5 ms).
- Copying shared `Arc<str>` values between threads made a join slower on 2 threads than on 1.

## Decision

- A physical plan is a set of **pipelines**. A pipeline is one source, a chain of transforms
  and one sink. A driver takes batches from the source and pushes each through the chain.
  - A **source** hands out morsels (`next(&self, ctx) -> Option<Batch>`); several workers may
    call it concurrently.
  - A **transform** is stateless per batch (`apply(&self, ctx, Batch) -> Batch`): filter,
    projection, hash-join probe. Shared read-only state (a sealed join table) lives behind `&self`.
  - A **sink** has a per-worker local state (`local()`, `consume(&mut Local, Batch) -> Flow`)
    and a `finish(Vec<Local>)` that combines them. Aggregation, join build, sort, limit and
    the result stream are sinks.
- A blocking operator ends one pipeline and starts the next: its `finish` produces the source or
  the shared state of the dependent pipeline. Pipelines run in dependency order.
- `consume` returns `Flow::More` or `Flow::Done`. `Done` stops the pipeline (`LIMIT`, `EXISTS`).
- The driver is resumable: it keeps its position between batches, so a root sink that hands
  batches to a client (pgwire portal, embedded cursor) can suspend the pipeline when the
  client stops reading. A bounded `Execute` then needs no materialized result.
- The first driver runs every pipeline on the calling thread. A parallel driver gives each
  worker its own sink state over the same source and transforms; operators do not change.
- Rules the operators follow from the start, so the parallel driver needs no rewrite:
  - no operator holds `&mut` state outside its sink-local state;
  - batches crossing a pipeline boundary carry text as dictionary codes or owned buffers, not
    per-value reference-counted strings;
  - a sink whose state grows with the number of groups or rows partitions it by hash, so the
    combine step is per partition.
- Storage row cursors ([ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md)) stay pull-based; a source adapts them.

## Alternatives considered

- **Pull operators (`next_batch`) everywhere, with exchange operators for parallelism:** same
  single-thread cost. Parallelism then needs exchange operators and thread-safe variants of
  each stateful operator, and control flow is hidden in call stacks, which makes suspension
  at a batch boundary and per-pipeline scheduling harder.
- **Async streams:** suspension for free, but an executor dependency in the query path
  ([ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md)) and no gain for CPU-bound work.
- **Keep both models:** preserves the split pull/push execution surface this unification removes.

## Consequences

- Every operator is implemented once against these three traits, retiring `Operator::next_batch`
  and the closure sinks.
- Parallel execution adds the multi-threaded driver, a parallel storage source, and partitioned
  sinks on top of the same operator traits.
- Push ÷ pull parity says nothing about kernels: the prototype's simple kernels are 2.7× slower
  than the engine on `sum` and 3.3× on a 1000-group text aggregate, where the engine aggregates
  inside the column scan. The unified executor must keep those scan-level kernels as source
  capabilities.
- Not measured: sort, limit, outer joins, spill, a parallel storage scan.

## Amendments

### 2026-12-15 — [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)

Implements single-threaded resumable batch-streaming pipelines and scan pushdown capabilities in `rizzdb-exec`.

### 2026-12-15 — [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)

Threads explicit `&QueryCtx` / `&dyn Resources` through every pipeline operator for memory reservations, spilling, and cancellation.
