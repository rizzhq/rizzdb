# ADR-0002 — Logical-only WAL with checksummed commit records

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0022](0022-persisted-representations.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0027](0027-partial-column-update-records.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)
- **Related:** [ADR-0001](0001-in-memory-authoritative-row-store.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0004](0004-timestamps-and-identifiers.md), [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0012](0012-catalog-ddl-and-manifest.md)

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
  - `CatalogRecord { format_version, commit_ts, catalog_version, change }` ([ADR-0012](0012-catalog-ddl-and-manifest.md)).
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
   CRC recorded in the manifest ([ADR-0012](0012-catalog-ddl-and-manifest.md)).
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
  - the high-water marks `next_sequence` per partition and `next_txn_id` ([ADR-0004](0004-timestamps-and-identifiers.md)).
- The checkpoint file is written and fsynced, and the directory fsynced, **before** a
  manifest that references it is published ([ADR-0012](0012-catalog-ddl-and-manifest.md)).
- The manifest references exactly one checkpoint. A WAL segment may be deleted only if all of
  its records are `<= checkpoint_ts` of that checkpoint, which is the case when the next
  segment's `first_commit_ts <= checkpoint_ts + 1`. Secondary representations do not hold back
  WAL deletion, because initially they are rebuilt after recovery ([ADR-0012](0012-catalog-ddl-and-manifest.md)).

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

## Amendments

### 2026-11-14

The initial WAL format (format 1: no segment salt, no `kind_version`) and format 1 checkpoints are no
longer read: the format 1 upgrade ([ADR-0018](0018-wal-v2-manifest-v2-and-io.md)) was removed.
A database holding them is refused with `Unsupported` naming the file and its format, and
`create` refuses its directory; no file is removed. The record layout and recovery rules of this
ADR hold for format 2 as [ADR-0018](0018-wal-v2-manifest-v2-and-io.md) amends them.

### 2026-11-26

Changes from the initial decision:

- Update records: besides full after-images there is a partial-column record, `MutationOp::Patch { base_ts, slots }` ([ADR-0027](0027-partial-column-update-records.md)).
- Framing: segments have a salted header and frames carry `synced_through`; the segment format is 6 (`SEGMENT_FORMAT`) and older formats are refused ([ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0023](0023-group-commit-and-watermarks.md) decision 5).
- A valid frame after an invalid one is no longer always corruption: it is accepted as a torn group when `synced_through` allows it ([ADR-0023](0023-group-commit-and-watermarks.md) decision 5).
- One full checkpoint with replay from `checkpoint_ts + 1` is replaced by per-component `replay_from` in the manifest ([ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0022](0022-persisted-representations.md), [ADR-0036](0036-manifest-edit-log.md)).
- A commit is not always acknowledged only after fsync: `Durability::Async` exists ([ADR-0023](0023-group-commit-and-watermarks.md) decision 4).
- Still holds: the WAL is logical only, one record per commit or DDL, a 16 MiB record limit, a torn tail is never truncated in place.

### 2026-11-26

The earlier amendment's "refused with `Unsupported` naming the file and its format"
no longer holds: a WAL segment or record payload of another format, older or newer, is refused
with `Error::UnsupportedFormat { file, kind, found, expected }`, and a manifest-less directory
that holds data with `ManifestMissing` ([ADR-0036](0036-manifest-edit-log.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md)).

### 2026-12-09 — [ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md)

Direct-run `Engine::bulk_load` on an empty, unindexed LSM table ([ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md)) is the sole
WAL-bypassing write path: it installs deep runs directly in an atomic manifest checkpoint at
`load_ts = t0 + 1` and advances the WAL watermark (`Durable::advance_for_bulk_load`) without
emitting per-row WAL records. Every normal OLTP transaction, DDL change, and fallback
`bulk_load_batched` write remains logical-WAL-only.

### 2026-11-02 — [ADR-0020](0020-stable-column-ids-and-schema-evolution.md)

Encodes WAL row mutations over stable append-only `ColumnId` slots validated against `catalog_version`.

### 2026-12-12 — [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

Adds atomic `KIND_CATALOG_AND_COMMIT` WAL frames committing staged DDL (`T`) and DML (`T + 1`) together.

### 2026-12-15 — [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)

Extends the logical WAL with untimestamped `KIND_TXN_CHUNK` frames finalized by `KIND_TXN_COMMIT` or `KIND_TXN_ABORT` for arbitrarily large transactions.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Governs derived-index WAL retention via manifest-registered `.seg` `min_replay_from` timestamps.

### 2026-12-18 — [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)

Stores values above 4 KiB (up to 1 GiB) in pre-synced immutable `.blb` files and logs 24-byte `BlobRef` descriptors in WAL mutations.
