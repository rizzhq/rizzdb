# ADR-0014 — LSM tree for the row-primary store

- **Status:** accepted
- **Created:** 2026-11-02
- **Supersedes:** [ADR-0001](0001-in-memory-authoritative-row-store.md)
- **Amended by:** [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md)
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0015](0015-column-primary-tables.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md)

## Context

The row-primary authority must hold data larger than memory. A B+tree with background page
flushing needs physical page logging (amending [ADR-0002](0002-logical-only-wal.md)); copy-on-write pages amplify random
writes; an LSM keeps the logical WAL sufficient and has the same shape as the column-primary
design (immutable files + in-memory part + manifest + compaction). Decided with the user
2026-11-02 after comparing expected OLTP costs (short ranges about 1.5–3× slower than a
B+tree, writes as fast or faster).

## Decision

- The row-primary store is an **LSM tree implemented in RizzDB** (no embedded library:
  [ADR-0001](0001-in-memory-authoritative-row-store.md)'s reason, owning and simulating recovery, holds).
- **Memtable** = the in-memory part, applied synchronously in the commit section, readable
  without blocking ([MVCC & Transactions](../internals/mvcc-and-transactions.md)).
- **Runs** = immutable sorted files of entries keyed by `(RowId, commit_ts)` holding the row
  image or a tombstone, with a Bloom filter and a block index each, named in the manifest
  ([Storage & WAL](../internals/storage-and-wal.md)). A memtable flush is a checkpoint of this component.
- **Versions are entries:** a read at `T` takes, per `RowId`, the newest entry with
  `commit_ts <= T` across memtable and runs. Compaction drops an entry if a newer entry of the
  same row has `commit_ts <=` the version horizon ([ADR-0017](0017-conflict-table-and-two-horizons.md)). It drops a tombstone only if its
  `commit_ts <=` the version horizon, it is the newest entry of its row at or below the horizon,
  and no run outside the compaction holds older entries of that row.
- **Key index** = a second LSM of `key → (RowId, commit_ts)` entries, versioned the same way
  (no set of `RowId`s per key; F7), one instance per table, part of the table's authority
  component (same checkpoint timestamp).
- **Primary-key ranges** are a key-index range scan plus one `RowId` lookup per row in the row
  LSM (runs are ordered by `RowId`, not by key). Keys that grow with insertion order keep
  `RowId` order close to key order, which keeps these lookups local.
- **Compaction** works in bounded steps ([ADR-0019](0019-lock-hold-invariant.md)), writes new runs, syncs them and installs
  them through the checkpointer's manifest switch.
- Read mitigations: Bloom filters, a decoded-block cache ([Storage & WAL](../internals/storage-and-wal.md) I/O), a small level 0.

## Alternatives considered

- **B+tree with page logging:** best point reads; amends [ADR-0002](0002-logical-only-wal.md) and adds a second durability
  model.
- **B+tree with copy-on-write pages:** simple recovery; high write amplification, one writer.
- **Embedded third-party LSM library:** fastest start; recovery we cannot own or simulate.

## Consequences

- One durability model for both authorities: files in the manifest plus logical WAL replay.
- Point reads and short ranges cost more than in a B+tree. Key ranges cost an extra lookup per
  row on top (above); the public "1.5–3×" figure for short ranges is for key-ordered LSMs and
  does not cover this; benchmarks measure point reads, `RowId` ranges and key ranges against the
  in-memory reference store and a B+tree baseline.
- Compaction must respect the lock-hold invariant to avoid latency spikes.

## Amendments

### 2026-12-16 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Consolidates the primary-key tree onto the ordered unique index machinery (`Tree::Index`) instead of a separate `Tree::Keys` implementation.

### 2026-12-29 — [ADR-0122](0122-sizeclassslabcache-and-unified-blockcache.md)

Replaces per-block heap caching with `SizeClassSlabCache` sharded over physical slabs from `MemoryArbitrator`.
