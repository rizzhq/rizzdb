# ADR-0023 — Group commit, three watermarks and an ordered publish stage

- **Status:** accepted
- **Created:** 2026-11-14
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

## Context

Holding the single commit-section mutex across `sync_data()` caps durable throughput at one commit
per disk fsync (~1–4k commits/s on NVMe/SSD), with fsync accounting for 95–98% of lock hold time
and commit latency growing linearly with concurrent writers.

## Decision

Split the commit pipeline across **three monotonic watermarks** and release the commit section
around disk `fsync`, while preserving single-owner state and contiguous visibility:

1. **Three watermarks:** `assigned_ts` (sequenced and appended to WAL), `durable_ts` (covered by
   `sync_data`), and `visible_ts` (applied and visible to snapshots), maintaining
   `visible_ts <= assigned_ts` and `durable_ts <= assigned_ts`.
2. **Four-stage pipeline with flat-combining publish:**
   - *Prepare* outside locks → *Sequence* under the commit section (FCW validation, conflict-table
     recording, WAL append without sync, enqueue to publish queue) → *Durability* outside the
     section (one elected leader calls `sync_data()` under leaf `LockClass::Durability` and raises
     `durable_ts` for the whole batch) → *Publish* under the section (any acquirer drains ready
     queue heads in strict `commit_ts` order).
3. **Drain invariant:** Every non-commit section holder (DDL, checkpoints, flush/compaction
   installs) drains the pipeline to `durable_ts == assigned_ts == visible_ts` first, guaranteeing
   nothing persisted ever covers an undurable timestamp.
4. **Torn-group recovery:** WAL frames carry `synced_through` so recovery accepts an unsynced
   torn group at the tail of the final segment while still failing closed on any corruption at or
   before an acknowledged `Sync` commit. Failed append/sync permanently poisons the engine and
   returns `CommitOutcomeUnknown`.

## Alternatives considered

- **Hold commit mutex across `fsync`:** Leaves throughput capped at one commit per fsync.
- **Separate publish turnstile with state moved out of the commit section:** Splits state
  ownership and forces every checkpoint/install caller to implement custom drains.
- **Parallel out-of-order apply with visibility masks:** Requires every storage engine and index
  to tolerate timestamp holes; unnecessary while ordered flat-combining publish scales well.
- **Default to `Durability::Async`:** Sacrifices acknowledged crash durability for OLTP workloads.

## Consequences

- Concurrent `Durability::Sync` writers amortize one `fsync` per batch while preserving strict
  contiguous visibility and zero I/O under the commit mutex
  ([ADR-0019](0019-lock-hold-invariant.md)).
- Checkpoints, DDL, and flush/compaction installs pay one drain of in-flight commits, and
  recovery enforces watermark-aware torn-group validation.

*Current specification:* [MVCC & Transactions](../internals/mvcc-and-transactions.md) and
[Storage & WAL](../internals/storage-and-wal.md).
