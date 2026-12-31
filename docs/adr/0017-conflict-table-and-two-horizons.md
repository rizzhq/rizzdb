# ADR-0017 — Recent-change table for conflicts, and two horizons

- **Status:** accepted
- **Created:** 2026-11-02
- **Amends:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0006](0006-snapshot-registry-and-gc-horizon.md), [ADR-0011](0011-deterministic-io-and-simulation.md)
- **Amended by:** [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0037](0037-change-driven-storage-policy.md), [ADR-0042](0042-maintenance-driver.md), [ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

## Context

Commit validation asks the row store whether a row or key changed after `read_ts`. With paged
or columnar authorities that would mean I/O under the commit mutex. A single GC horizon also
lets one long-lived snapshot hold every resource, memory included.

## Decision

- **Recent-change table:** in memory, `RowId → last commit_ts` and `key → last commit_ts`
  (inserts, updates and deletes; a delete records the key the transaction read), written in
  the commit section, read by validation only. Uniqueness at insert time uses
  `Authority::key_owner` at the transaction's snapshot, outside the commit section.
- **Transaction kinds are fixed at begin.** `begin()` starts a read-write transaction;
  `begin_read_only()` and `read_at(ts)` start read-only ones, which reject writes with
  `Error::ReadOnlyTransaction`. Internal pins (representation builds, compactions,
  checkpoints, subscriptions) are *maintenance pins*: version horizon only and never revoked;
  they count toward retained bytes and the flushing rule below like read-only snapshots, and
  long operations re-pin per batch where their result allows it.
- **Two horizons:**
  - *Conflict horizon* = the oldest `read_ts` among read-write transactions that are within
    their age limit (or `visible_ts`). The recent-change table is pruned at it. Because the
    kind is fixed at begin, and a commit checks the transaction's age **before** validation, no
    transaction that can still commit is ever below it.
  - *Version horizon* = the oldest snapshot of any kind, maintenance pins included. It bounds
    old versions, retained generations, delete bitmaps and key-owner history.
- **Pin policy:**
  - Read-write transactions have a **hard age limit** (default 15 minutes, configurable): at
    their next operation or at commit past it they fail with `SnapshotTooOld`.
  - Read-only snapshots are **guaranteed 24 hours** (configurable). Older ones live while
    *retained bytes* stay within the **retention budget** (default: the live data size, at
    least 1 GiB, configurable). Retained bytes = bytes of versions, generations and runs that
    the version horizon keeps and the conflict horizon would not (measured per component at
    prune time). While over budget, the oldest read-only snapshot older than 24 hours is
    revoked (its next read fails with `SnapshotTooOld`) and the horizon is recomputed,
    repeatedly, until under budget or none is older than 24 hours. If the budget is exceeded
    and every read-only snapshot is younger than 24 hours, nothing is revoked: the guarantee
    wins, a metric and a warning report it, and writes continue until the disk is full (`Io`).
  - **Flushing:** in-memory parts (deltas, memtables, old generations) retained only by
    read-only snapshots or maintenance pins older than 60 seconds are flushed to disk as runs
    or segments and released.
- **Clock seam** (amends [ADR-0011](0011-deterministic-io-and-simulation.md)): pin ages use a **monotonic** `Clock` from the engine
  configuration (`Instant`-like: never steps back), a deterministic simulated clock in tests.
  Wall-clock time is used for nothing that decides correctness.

## Alternatives considered

- **One hard age limit for all snapshots:** forbids long analytical queries.
- **Unbounded pins** (PostgreSQL): nothing fails; memory and disk grow without bound.
- **Classifying a transaction at its first write:** needs a check at every first write against
  the last prune; an explicit read-only begin is simpler and lets the engine know the kind
  before pruning.

## Consequences

- Validation never does I/O; its memory is bounded by 15 minutes of writes.
- Applications use `begin_read_only` (or `read_at`) for long queries; a long `begin()` that
  only reads is limited to 15 minutes.
- Disks must hold up to a day of version churn in the worst case; metrics show the oldest
  snapshot's age and the retained bytes.

## Amendments

### 2026-11-02

Accepted in full with these clarifications:

1. An **excluded** pin (expired read-write, revoked read-only) is removed from the registry and
   counts in neither horizon; the version horizon is the oldest *live* snapshot. Every read
   re-checks exclusion after reading (read guard) instead of revocation waiting for readers.
2. Revocation targets the read-only pins at the version horizon only; if the horizon is held by
   a read-write, maintenance or protected read-only pin, nothing is revoked.
3. Retained bytes are defined per component. an earlier revision defines the reference authority's: the
   encoded sizes of the versions superseded by updates and deletes committed in
   `(version horizon, conflict horizon]`. Other components add theirs when they arrive.
4. The flushing rule is deferred until on-disk LSM and columnar storage exist.
5. Monotonic time is `MonoTime` from `EngineConfig::clock`; `Instant::now` and
   `SystemTime::now` are disallowed outside measurement code.
6. The recent-change table is pruned only inside the commit section; GC only publishes the
   conflict horizon. A commit prunes, then checks the transaction's age, then validates.
7. Maintenance pins are never revoked, but a pending compaction (optional work) is cancelled
   with its pin when older than the read-only guarantee or when it holds the horizon over
   budget.
8. With the `DurableState` mirror removed, row-level record rules are no longer
   checked before the WAL append in release builds. A shadow validator checks every record in
   all test and bench harnesses, and recovery **fails hard**, naming the record, if a replayed
   record violates them. An operator option to stop replay before such a record and report the
   lost suffix is a follow-up for later work (recovery v2).

### 2026-11-23

The **flushing** bullet ("in-memory parts retained only by read-only snapshots or maintenance
pins older than 60 seconds are flushed") is replaced by [ADR
0037](0037-change-driven-storage-policy.md) decision 3: memory retained by pins is bounded by
the write buffer and its budget rule, not by pin age. A quiet table's memtable under a long pin
is frozen by the WAL-retention rule (`checkpoint_wal_bytes` of WAL since its first entry) or the
budget rule. Pin ages still read the clock for the horizons and revocation, which this note does
not change.

### 2026-11-26

Changes from the initial decision:

- The table's keys are encoded `Key`s, plus the tuples of unique ordered indexes (`KeySpace::{Primary, Index}`) ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md) decision 4).
- With three watermarks the table is written in the sequence step ([ADR-0023](0023-group-commit-and-watermarks.md) decisions 1–2).
- The flushing bullet (pins older than 60 s) is replaced by [ADR-0037](0037-change-driven-storage-policy.md)'s rules (already noted below).
- **Unstated condition:** the horizons advance, and the table is pruned, only when `gc()` is called; no engine task calls it. An engine-owned maintenance driver is a future item.

### 2026-12-10

Extends long-snapshot GC and bitmap-index dirty-set (`D`) maintenance:
- **`O(log |D|)` dirty-set retention accounting:** `PMap` maintains exact subtree key counts (`PMap::count_le`), and `EngineInner::retained_bytes` / `RetentionStats::retained_bytes` include attached bitmap-index dirty-set entries in `(horizons.version, horizons.conflict]` (`DIRTY_ROW_BYTES = 224` per dirty position-row entry), allowing `gc()` to revoke expired-guarantee read-only horizon holders under `PinPolicy::retention_budget` even on `INSERT`-only workloads with zero superseded authority row versions.
- **Stationary-horizon prune watermark (`IndexShared::pruned_through`):** Each bitmap position records the highest `horizon.min(visible_ts)` cleanly pruned with zero skipped rows (reset on attach, disconnect, rebuild, or drop), preventing `maintain_index` and `prune_indexes` from spinning in `size_prunes`, re-walking LSM version chains, or taking `CommitSection` while `version_horizon` is stationary.
- **Protected-snapshot dirty shedding (`EngineConfig::max_index_dirty_bytes` = `64 MiB`):** When an attached bitmap index's `dirty_bytes` exceeds `max_index_dirty_bytes`, maintenance first prunes at the live `horizons.version` (waking `StorageTask::Gc` instead of shedding ahead of revocation if an expired-guarantee read-only snapshot holds `horizons.version` over `retention_budget`), and if a protected snapshot still keeps `dirty_bytes` above `max_index_dirty_bytes`, sheds `D` by pruning all positions of that index up to `visible_ts` (`IndexStats::dirty_shed_prunes`), advancing `IndexRoot::lower` so memory stays bounded while the protected snapshot remains unrevoked and falls back to the table authority via `NotCovered`.

### 2026-12-11

Extends `ConflictTable` with symmetric cross-table key-existence conflict spaces so Snapshot Isolation transactions enforcing foreign-key references cannot leave orphaned child rows in either commit order (including against sequenced, in-flight commits):

- **`KeySpace` additions:** `PrimaryFreed` (recorded for `WriteOp::Delete` primary keys), `PrimaryRef` (recorded for `Txn::assert_pk_exists` dependencies), `IndexFreed(IndexId)` (recorded for `WriteIndexes::freed` unique-index tuples), and `IndexRef(IndexId)` (recorded for `Txn::assert_unique_index_exists` dependencies). All share the existing `keys` map, `by_ts` pruning queue, `2 × recorded` prune budget, and `O(1)` `heap_bytes()` accounting.
- **Validation symmetry:** At commit (`validate_and_assign`), a transaction holding a key reference aborts with `WriteConflict` if the referenced key space was freed (or table bulk-loaded) after `read_ts` (and checks parent table/index liveness if `catalog_version` advanced); symmetrically, a transaction deleting a primary key or freeing a unique-index tuple aborts with `WriteConflict` if the corresponding `PrimaryRef` or `IndexRef` was recorded after `read_ts`. Non-key parent updates and writes on disjoint keys remain concurrent.
- **Savepoint & abort hygiene:** `Txn::key_refs` is captured and restored by `TxnSavepoint::savepoint` / `rollback_to`, and aborted transactions never write to `ConflictTable`.

### 2026-12-15

A transaction whose staged catalog change drops a table that existed at its snapshot (`DROP
TABLE`, or the old table a `TRUNCATE` replaces) fails with `WriteConflict` (SQLSTATE 40001) when
that table's last mutation or direct-run bulk load is after the transaction's `read_ts`. The
check runs in the commit section next to the `CREATE UNIQUE INDEX` rule and uses the same
per-table `last_mutation`. Before it, the drop discarded rows another session had committed (and
been acknowledged for) after the snapshot; PostgreSQL blocks such a writer on the table lock, and
first-committer-wins aborts the later committer instead.

### 2026-11-28 — [ADR-0042](0042-maintenance-driver.md)

Schedules periodic background `Engine::gc` ticks automatically on `WorkerPool` whenever commits or pin releases occur.

### 2026-12-09 — [ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md)

Records `(table, load_ts)` in `ConflictTable::record_bulk_load` so concurrent writers predating a direct-run bulk load abort under FCW.

### 2026-12-15 — [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)

Tracks chunked transactions in `ConflictTable` via compact per-table `RowId` bitmaps and key filters.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Replaces resident `max_index_dirty_bytes` shedding with `.seg` `min_replay_from` GC capping and merge-time dirty-bit settlement.

### 2026-12-17 — [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)

Accounts `ConflictTable` under `MemoryClass::ResidentMeta` in `MemoryManager` with pressure-scaled pruning.

### 2026-12-18 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Unifies `ConflictTable` onto `KeySpace::Index*`, mapping primary-key index conflicts back to `ConflictTarget::Key`.
