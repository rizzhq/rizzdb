---
id: ADR-0078
title: "Physical execution is push pipelines of sources, transforms and sinks"
status: accepted
created: 2026-12-15
issues: [ISS-pygb]
---

# ADR-0078 — Physical execution is push pipelines of sources, transforms and sinks

## Context

ADR-0077 sets one physical operator tree as the target and leaves its interface open. Today
three operators pull (`Operator::next_batch`), while joins and streams push batches into
closures. The interface must let a pipeline run on several threads later (MS-0010) without a
second rewrite of every operator, and must not cost single-thread speed now.

`experimental/rizzdb-pipeline-proto` implements scan, filter, hash aggregate and hash join in
both models over the same kernels. Bench-host medians
([iss-pygb-results.md](../experiments/iss-pygb-results.md), run `ms36-pipeline-1`, 13 queries
over 1 000 000 rows):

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
- Storage row cursors (ADR-0067) stay pull-based; a source adapts them.

## Alternatives considered

- **Pull operators (`next_batch`) everywhere, with exchange operators for parallelism:** same
  single-thread cost. Parallelism then needs exchange operators and thread-safe variants of
  each stateful operator, and control flow is hidden in call stacks, which makes suspension
  at a batch boundary and per-pipeline scheduling harder.
- **Async streams:** suspension for free, but an executor dependency in the query path
  (ADR-0050) and no gain for CPU-bound work.
- **Keep both models:** that is the current state ADR-0077 removes.

## Consequences

- MS-0038 implements every operator once against these three traits. `Operator::next_batch` and
  the closure sinks are removed there.
- MS-0010 adds the parallel driver, a parallel storage source and partitioned sinks.
- Push ÷ pull parity says nothing about kernels: the prototype's simple kernels are 2.7× slower
  than the engine on `sum` and 3.3× on a 1000-group text aggregate, where the engine aggregates
  inside the column scan. MS-0038 must keep those scan-level kernels as source capabilities.
- Not measured: sort, limit, outer joins, spill, a parallel storage scan.
