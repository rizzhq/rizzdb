# ADR-0081 — Large transactions are WAL chunks with a commit record and a spilled write set

- **Status:** accepted
- **Created:** 2026-12-15
- **Amends:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0004](0004-timestamps-and-identifiers.md), [ADR-0014](0014-lsm-row-store.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0037](0037-change-driven-storage-policy.md), [ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md), [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md), [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md)
- **Amended by:** [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0102](0102-unified-transaction-write-overlay-for-spilled.md), [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)
- **Related:** [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

## Context

A transaction is one WAL frame of at most 16 MiB (`MAX_RECORD`) and its write set is an
in-memory map that no memory budget charges. A larger `UPDATE` or `INSERT ... SELECT` fails
with `TransactionTooLarge` (54000). Three more places assume a small transaction: validation
and conflict recording walk every key under the commit lock, publish inserts every row into
one memtable, and WAL frames are dense in commit timestamp (each frame is the next timestamp).
The WAL must stay the complete logical log ([ADR-0002](0002-logical-only-wal.md)): backup, point-in-time recovery and
change subscriptions read it.

## Decision

**Two shapes.** A transaction whose encoded write set fits one frame commits as today. A
larger one is a *chunked* transaction. Nothing else in the engine distinguishes them.

**Write set.** The write set is charged to the transaction's memory account ([ADR-0080](0080-explicit-query-context-one-memory-reservation.md)). Above
`write_set_spill_bytes` its sorted content is written to a private run file in the LSM run
format and the map is cleared. Reads inside the transaction merge the map and its private
runs, newest first, ahead of the snapshot. More than eight private runs are merged. Private
runs are registered with the existing run guard and retire queue, so rollback and crash
cleanup delete them. A savepoint is a sequence number in the write set; rolling back to it
masks later entries.

**WAL.** Segment format 8, payload format 7; older segments are refused as today.

- `KIND_TXN_CHUNK`: transaction id, chunk number, mutations in the commit payload's encoding,
  at most 4 MiB. A chunk has no commit timestamp and is outside the dense-timestamp rule.
- `KIND_TXN_COMMIT`: an ordinary timestamped frame with the transaction id, chunk count, a
  checksum over the chunks' CRCs, the catalog changes if any, and the last mutations.
- `KIND_TXN_ABORT`: optional, lets readers forget a transaction's chunks early.
- One mutation must fit one chunk; `TransactionTooLarge` remains for that case and for a
  configured `max_transaction_bytes`.

**Commit.** Chunks are appended during commit preparation, outside the commit lock, each under
the WAL append lock only, interleaved with other transactions' frames. They need no sync of
their own: the sync that makes the commit frame durable covers them. Validation of a chunked
transaction runs in passes outside the commit lock against the conflict table up to a
recorded timestamp; under the lock only commits after that timestamp are checked, and the
pass repeats if that window is above a fixed bound. The conflict table records a chunked
transaction's rows as one row-id bitmap per table and its unique keys as a key filter.

**Publish.** A chunked transaction's private runs are installed as level-0 runs stamped with
its commit timestamp, by one manifest edit, the way direct-run bulk load installs runs
([ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md)). Publish stays constant-time under the lock and the memtable budget holds. Until
derived indexes are segments ([ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)), their deltas for a chunked transaction are applied at
publish as today.

**Recovery.** Replay indexes chunks by transaction id while scanning. A commit frame whose
chunk count and checksum match applies the transaction: if its run install is in the manifest
the chunks are skipped, otherwise they are replayed through the same spill-and-install path.
Chunks with no commit frame at the end of the log are discarded; that is not corruption. A
commit frame with missing or mismatching chunks is corruption. The torn-tail rule is unchanged.

**WAL retention.** A segment is kept while it holds a chunk of a transaction that is in flight
or whose commit is not yet covered by a flushed manifest edit. Replay scans every retained
segment for chunks and applies frames above the replay timestamp.

## Alternatives considered

- **Raise `MAX_RECORD`:** the whole transaction still sits in memory and under the lock.
- **Install runs without logging the rows (as bulk load does):** the WAL would no longer be the
  complete log for an ordinary transaction, so every WAL reader needs a second input.
- **Write chunks while the transaction runs:** the WAL fills with rows of transactions that
  later abort, and read-your-writes still needs its own structure.
- **Publish through the memtable:** one transaction would exceed the memtable budget and stall
  writers behind the flush.

## Consequences

- Transaction size is bounded by disk and `max_transaction_bytes`, not by memory.
- WAL readers (recovery, backup, subscriptions) must group chunks by transaction id.
- A long chunked commit holds WAL segments; retention metrics must show it.
- New crash points: between chunks, between the last chunk and the commit frame, between the
  commit frame and the run install. Each requires deterministic simulation coverage.
- To revisit: the spill threshold and chunk size once measured under write workloads.

## Amendments

### 2026-12-22

Clarifies and completes four implementation contracts for chunked transactions:

1. **Direct L0 run install & recovery (no dirty-memtable mixing):** Before installing or replaying a
   chunked commit at `commit_ts` into an LSM table, any non-empty pre-commit memtable (`< commit_ts`)
   is frozen and flushed first. The chunked commit's row and ordered-index L0 runs are built
   directly on disk outside `CommitGuard` (using bounded external sorting for index trees) and
   installed atomically at `min_ts == max_ts == commit_ts` in one manifest edit (`AddL0Runs`),
   avoiding mixed `[older, commit_ts]` + `[commit_ts, commit_ts]` L0 runs.
2. **Boundary-aware `IntraL0` compaction and derived-index deltas:** `Picker::intra_l0` never
   splits a contiguous group of same-timestamp L0 runs across a partial merge (expanding the pick
   range across any `pair[0].min_ts == pair[1].max_ts` tie). `IndexSegmentsEntry::check` likewise permits adjacent single-ts
   delta segments emitted by one chunked commit during recovery.
3. **Orphan-chunk `txn_id` monotonicity:** WAL recovery advances `next_txn_id` past every valid
   WAL frame's `txn_id` — including uncommitted `KIND_TXN_CHUNK` and `KIND_TXN_ABORT` frames —
   matching PostgreSQL's monotonic XID advancement invariant, preventing `txn_id` reuse against
   surviving orphan chunks.
4. **Savepoint-compatible write-set spill:** Spilling is permitted while savepoints are active.
   When a spill triggers under open savepoints, pre-savepoint in-memory deltas are split and
   pinned to exact `(write_runs, key_runs)` boundaries in `SpilledWriteSet`; subsequent spills
   under the topmost savepoint compact only above its boundary, and `rollback_to` truncates both
   in-memory undo and spilled runs past the savepoint's boundary.

### 2026-12-17 — [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)

Charges transaction write-set spill buffers against `MemoryManager` (`MemoryClass::TxnSpill`).

### 2026-12-18 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Builds chunked-transaction primary-key L0 runs on `Tree::Index(pk_id)` under WAL segment v9 / payload v8.

### 2026-12-23 — [ADR-0102](0102-unified-transaction-write-overlay-for-spilled.md)

Replaces separate `writes` + `SpilledWriteSet` read paths with a private `WriteOverlay` / streaming `TableWriteIter` across all transaction reads.

### 2026-12-23 — [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md)

Routes `txn-spill-*.tmp` write-set spill readers through the shared bounded `FilePool`.

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Drives concurrent `TxnSpill` thresholds from `ConsumerGuard::fair_budget()` and `MemoryGuard::try_grow`.
