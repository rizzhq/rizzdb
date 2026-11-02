# 0014. LSM tree for the row-primary store

- **Status:** Proposed
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.2, question 1)
- **Related:** ADR 0002, 0013, 0015, 0018; README open question 1

## Context

The row-primary authority must hold data larger than memory. A B+tree with background page
flushing needs physical page logging (amending ADR 0002); copy-on-write pages amplify random
writes; an LSM keeps the logical WAL sufficient and has the same shape as the column-primary
design (immutable files + in-memory part + manifest + compaction). Decided with the user
2026-11-02 after comparing expected OLTP costs (short ranges about 1.5–3× slower than a
B+tree, writes as fast or faster).

## Decision

- The row-primary store is an **LSM tree implemented in NexDB** (no embedded library: ADR
  0001's reason, owning and simulating recovery, holds).
- **Memtable** = the in-memory part, applied synchronously in the commit section, readable
  without blocking (ADR 0016).
- **Runs** = immutable sorted files of entries keyed by `(RowId, commit_ts)` holding the row
  image or a tombstone, with a Bloom filter and a block index each, named in the manifest
  (ADR 0018). A memtable flush is a checkpoint of this component.
- **Versions are entries:** a read at `T` takes, per `RowId`, the newest entry with
  `commit_ts <= T` across memtable and runs. Compaction drops entries no snapshot at or above
  the version horizon (ADR 0017) can see, and tombstones once no older run holds the row.
- **Key index** = a second LSM of `key → (RowId, commit_ts)` entries, versioned the same way
  (no set of `RowId`s per key; F7).
- **Compaction** works in bounded steps (ADR 0019), writes new runs, syncs them and installs
  them through the checkpointer's manifest switch.
- Read mitigations: Bloom filters, a decoded-block cache (ADR 0018 I/O), a small level 0.

## Alternatives considered

- **B+tree with page logging:** best point reads; amends ADR 0002 and adds a second durability
  model.
- **B+tree with copy-on-write pages:** simple recovery; high write amplification, one writer.
- **Embedded LSM library (RocksDB, fjall):** fastest start; recovery we cannot own or simulate.

## Consequences

- One durability model for both authorities: files in the manifest plus logical WAL replay.
- Point reads and short ranges cost more than in a B+tree; measured in P1.
- Compaction must respect the lock-hold invariant to avoid latency spikes.
