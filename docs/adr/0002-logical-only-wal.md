# ADR-0002 — Logical-only WAL with checksummed commit records

- **Status:** accepted
- **Created:** 2026-10-31
- **Related:** [ADR-0001](0001-in-memory-authoritative-row-store.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)

## Context

The README asks whether to log only logical commits or to combine them with physical
page/manifest logging. With an in-memory authoritative store ([ADR-0001](0001-in-memory-authoritative-row-store.md)) there are no pages
to protect, so physical logging has nothing to do. We still need an exact definition
of when a commit is durable, how a torn write is detected, and what a checkpoint contains.

## Decision

### Records

- The WAL contains **one record per committed transaction or DDL statement**, each with a
  unique, dense `commit_ts` ([ADR-0003](0003-single-commit-sequencer.md)):
  - `CommitRecord { format_version, commit_ts, txn_id, catalog_version, mutations: Vec<RowMutation> }`
  - `CatalogRecord { format_version, commit_ts, catalog_version, change }` ([MVCC & Transactions](../internals/mvcc-and-transactions.md)).
- `catalog_version` in a record is the catalog version **current at its `commit_ts`**, not the
  transaction's snapshot version.
- `RowMutation` carries the **full after-image** of the row for insert and update (all
  columns), and only the `RowId` for delete (tombstone). Column diffs are a later
  optimization.
- WAL records are only written for transactions that passed validation. There are no
  begin, abort or prepare records.
- Maximum encoded record size: 16 MiB. Larger commits are rejected with `TransactionTooLarge`.
  Bulk loaders commit in batches through the normal path.

### Framing

- Frame: `len: u32 LE | crc32c: u32 LE | payload`, where the CRC covers `len` and `payload`.
- A frame is **invalid** if `len == 0`, `len` exceeds the maximum, the frame extends past the
  end of the file, the CRC does not match, or the payload does not decode.
- **A fully written, valid record is the commit decision.** There is no separate commit
  marker. A commit is *acknowledged* only after the fsync covering its record returns success.

### Segments

- WAL files are segments `wal-<first_commit_ts>.log`, rolled by size. Segments are **not**
  listed in the manifest. Recovery finds them by listing `wal-*.log` in the directory.
- On rollover the new file is created, then the **directory is fsynced before any record in
  the new segment is acknowledged**.

### Recovery

1. Load the newest valid manifest and its checkpoint, verifying the checkpoint's length and
   CRC recorded in the manifest ([MVCC & Transactions](../internals/mvcc-and-transactions.md)).
2. Replay records with `commit_ts > checkpoint_ts` in segment order.
3. **Contiguity:** the first replayed record must have `commit_ts == checkpoint_ts + 1`, and
   each next one `prev + 1`, including across segment boundaries. A gap is a hard error
   (`WalCorrupted`).
4. **Tail:** at the first invalid frame, scan the rest of the *last* segment. If it contains
   only zero bytes or no further valid frame (checked at every following byte offset), the
   tail is torn. If any valid frame follows, or an invalid frame occurs in a non-last segment,
   recovery fails with `WalCorrupted`.
5. **Re-persist:** if any record was replayed or the tail was torn, recovery writes a
   checkpoint at the recovered `visible_ts` and starts a new segment before accepting commits.
   Replayed bytes may be readable without being durable (a failed fsync before a restart), and
   no frame is ever appended after a torn tail. Torn tails are therefore never truncated in
   place; the old segments are deleted once the checkpoint covers them.

### Checkpoints

- The checkpointer takes, **in one step under the commit-section lock** ([ADR-0003](0003-single-commit-sequencer.md)),
  `checkpoint_ts = visible_ts`, a pin at it, a copy of the catalog at that point, and the
  values of `next_sequence` and `next_txn_id`. Row versions are then read through the pin
  outside the lock. This ties every part of the checkpoint to the same `checkpoint_ts`.
- A checkpoint is the full latest committed state at `checkpoint_ts` (the primary-key map is
  not stored; it is rebuilt from the rows on load):
  - per table, every live row's latest version **with its original `commit_ts`** (deleted
    rows are omitted),
  - the full catalog at the checkpoint's `catalog_version`,
  - the high-water marks `next_sequence` per partition and `next_txn_id` ([MVCC & Transactions](../internals/mvcc-and-transactions.md)).
- The checkpoint file is written and fsynced, and the directory fsynced, **before** a
  manifest that references it is published ([MVCC & Transactions](../internals/mvcc-and-transactions.md)).
- The manifest references exactly one checkpoint. A WAL segment may be deleted only if all of
  its records are `<= checkpoint_ts` of that checkpoint, which is the case when the next
  segment's `first_commit_ts <= checkpoint_ts + 1`. Secondary representations do not hold back
  WAL deletion, because initially they are rebuilt after recovery ([MVCC & Transactions](../internals/mvcc-and-transactions.md)).

## Alternatives considered

- **Logical plus physical page logging:** needed only with a paged store, not an in-memory row map.
- **Separate commit-marker record:** two writes per commit and an extra recovery case, with
  no benefit when the whole record is checksummed.
- **Logging every statement or intent before commit:** useful for long transactions and
  distributed 2PC, but unnecessary single-node.
- **Treating any invalid frame as a torn tail:** silently drops valid later commits after
  bit rot in the middle of the log.

## Consequences

- Recovery is a simple prefix replay with explicit gap and corruption detection, which makes
  it easy to test exhaustively.
- A record that was written but whose fsync did not return success may or may not survive
  a crash. The caller gets `CommitOutcomeUnknown` ([ADR-0003](0003-single-commit-sequencer.md)), and tests accept either outcome.
- A paged store or distributed 2PC will require new record kinds. `format_version` in each
  record allows that without breaking existing logs.

*Current specification:* [Storage & WAL](../internals/storage-and-wal.md).
