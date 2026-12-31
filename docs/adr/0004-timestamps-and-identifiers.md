# ADR-0004 — Timestamps and identifiers

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md)
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md)

## Context

The README requires transaction IDs, commit timestamps, schema versions and
representation-local identifiers to stay separate concepts, and requires `RowId` to be
independent of physical location. These types appear in every crate, so they must be fixed
.

## Decision

- `Timestamp(u64)`: a single-node monotonic logical counter. `0` means "before any commit";
  the first commit has timestamp 1.
  Only the commit sequencer ([ADR-0003](0003-single-commit-sequencer.md)) produces new commit timestamps, and they are dense.
- `TxnId(u64)`: a separate monotonic counter, never used or compared as a timestamp, and
  never reused by any durable record.
- `RowId { partition_id: PartitionId, sequence: u64 }`: `sequence` is allocated per
  `(table, partition)` at insert time, starting at 0. A sequence that appears in any durable record (WAL or checkpoint) is **never
  reused, even after deletion and GC**. Values allocated by transactions that never committed
  durably (aborts, crashes) may be handed out again after a restart. That is safe, because
  nothing durable refers to them.
- **High-water marks:** `next_sequence` per `(table, partition)` and `next_txn_id` are stored in every
  checkpoint, captured together with `checkpoint_ts` under the commit-section lock ([ADR-0002](0002-logical-only-wal.md)).
  Recovery sets each to the maximum of the checkpoint value, the highest value seen in replayed
  WAL records + 1, and (as a defensive check) the highest live sequence + 1. The live rows alone
  are not enough, because the row with the highest sequence may have been deleted and
  garbage-collected.
- `Snapshot { read_ts: Timestamp, catalog_version: CatalogVersion }`. Because DDL consumes a
  `commit_ts` ([ADR-0012](0012-catalog-ddl-and-manifest.md)), `catalog_version` is determined by `read_ts`. Both are captured
  together when the snapshot is pinned ([ADR-0006](0006-snapshot-registry-and-gc-horizon.md)).
- `CatalogVersion(u64)`: incremented by DDL. It is a separate concept from timestamps.
- All IDs are newtypes. Raw integers appear only as fields inside identifier types, never as
  bare function parameters or return values across crate boundaries.
- Representation-local positions (segment ordinal, bitmap bit) are separate types that map
  to `RowId` and are never exposed in the query API.

## Alternatives considered

- **Hybrid logical clocks or wall-clock timestamps:** needed for a distributed runtime, not
  a single-node engine. A newtype makes a later change local.
- **Using `TxnId` as the commit order:** conflates start order with commit order and breaks
  SI reasoning.
- **Recovering counters as `max(live) + 1`:** reuses IDs after delete and GC, which violates
  invariant 4.

## Consequences

- Each table initially runs a single partition (`partition_id = 0`), while keeping the type ready for partitioning.
- Changing to HLC timestamps later changes how timestamps are produced, not the visibility
  rule.
- Allocated but never committed sequences (aborted inserts) leave gaps. That is fine.

## Amendments

### 2026-11-26

Changes from the initial decision:

- `RowId` is `{ sequence: u64 }`, 8 bytes, allocated per table; `PartitionId` is deleted until partitions exist ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md) decision 5).
- `next_sequence` is stored in each table's manifest component and `next_txn_id` in the system component, not in one checkpoint ([ADR-0018](0018-wal-v2-manifest-v2-and-io.md)).
- Still holds: the `Timestamp`, `TxnId` and `CatalogVersion` newtypes and `Snapshot { read_ts, catalog_version }`.

### 2026-12-15 — [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)

Advances `next_txn_id` past untimestamped `KIND_TXN_CHUNK` and `KIND_TXN_ABORT` WAL frames during recovery.

### 2026-12-15 — [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md)

Allocates a fresh `TxnId` on `Txn::rollback_to_fresh_snapshot` during first-statement row-lock wait retries.
