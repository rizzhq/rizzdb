# ADR-0051 — Direct-run bulk load and Executor-based parallel encoding and index builds

- **Status:** accepted
- **Created:** 2026-12-09
- **Amends:** [ADR-0002](0002-logical-only-wal.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0040](0040-online-backup.md)
- **Amended by:** [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0112](0112-pull-based-resumable-portals-and-embedded-facade.md)
- **Related:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0015](0015-column-primary-tables.md), [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md), [ADR-0036](0036-manifest-edit-log.md)

## Context

Bulk-ingesting 1M+ rows into an empty table through normal OLTP transactions pays WAL
serialization, memtable insertion, L0 flush, and compaction amplification twice (rows + keys) and
single-threaded column encoding / secondary index construction. We needed high-throughput initial
loading without introducing an out-of-band offline loader tool or violating [ADR-0011](0011-deterministic-io-and-simulation.md) (all
concurrency through `Executor`).

## Decision

1. **Direct-run `Engine::bulk_load` (fast path with automatic transactional fallback).**
   - When the target table is an empty, unindexed LSM table (`RowStorage::Lsm` or
     `RowStorage::Column`) with no derived index entries in the manifest, `Engine::bulk_load`
     flushes a clean checkpoint at `t0`, validates and encodes incoming rows directly into deep
     (`LEVELS - 1`) `Rows` and `Keys` runs stamped at `load_ts = t0 + 1`, writes a new system file,
     installs a single atomic `ManifestEdit` (`Checkpoint { checkpoint_ts: load_ts }`, table runs,
     and `RaiseReplayFrom` on other tables), and advances the WAL watermark via
     `Durable::advance_for_bulk_load` under an exclusive `bulk_gate` write lock + `COMMIT` section.
   - Because direct `bulk_load` bypasses per-row WAL logging ([ADR-0002](0002-logical-only-wal.md) amendment), it must never
     interleave with an active [ADR-0040](0040-online-backup.md) online backup manifest hold (fall
     back to WAL-logged batched transactions or serialize against backup holds).
   - For non-empty, indexed, `Reference`, or in-memory tables, `bulk_load` falls back automatically
     to batched 5,000-row MVCC transactions (`bulk_load_batched`).
2. **`Executor`-based parallel encoding and bulk index builds.**
   - When `Executor::concurrent_workers() >= 1`, `bulk_load_write` pipelines closed `GroupBuilder`s
     onto worker threads (bounded to `workers.min(4)` in-flight groups) with a caller-side
     work-stealing fallback mutex so 0-worker or `SimExecutor` environments never deadlock.
   - Bulk `FtsIndex` and `JsonBitmapIndex` builds similarly shard input row-group batches across
     `Executor` workers and deterministically merge sorted per-worker shards before writing the
     persisted index file, keeping [ADR-0011](0011-deterministic-io-and-simulation.md) deterministic simulation intact.

## Alternatives considered

- **Streaming all bulk rows through WAL + memtable:** simpler crash/backup coupling, but ~3–5×
  slower ingestion and double write amplification on initial database seeding.
- **Spawning ad-hoc `std::thread` / `rayon` pools:** violates [ADR-0011](0011-deterministic-io-and-simulation.md) (disallowed `std::thread`)
  and breaks deterministic simulation and bounded worker budgets on small containers.

## Consequences

- Initial 1M-row column-primary seeding runs at multi-core speed with zero L0 compaction churn
  while preserving MVCC snapshot isolation (`commit_ts = t0 + 1` is invisible to snapshots `<= t0`).
- Direct-run `bulk_load` is the sole WAL-bypassing write path in the engine; any feature assuming
  every state transition after an older manifest is WAL-replayed (specifically [ADR-0040](0040-online-backup.md) online
  backup) must coordinate with it.

## Amendments

### 2026-12-09

Hardened direct-run `bulk_load` under concurrent writers and crashes:

1. **Table-level conflict horizon:** direct install records `(table, load_ts)` in
   `ConflictTable::record_bulk_load` (pruned via `Entry::BulkLoad(table)` at `conflict_horizon`),
   causing any concurrent transaction with `read_ts < load_ts` that writes to `table` to abort with
   `WriteConflict` instead of inserting duplicate primary keys.
2. **Exact `replay_from == t0` precondition:** before emitting `RaiseReplayFrom { ts: load_ts }`
   for other tables, both the pre-check and the exclusive `bulk_gate` + `manifest` check require
   `previous.checkpoint_ts == t0` and every other table entry's `replay_from() == t0` (so no
   WAL-only commit after an older freeze is ever skipped on crash recovery).
3. **Atomic sequence reservation & ranked lock:** `CommitPipeline::bulk_gate` is ranked at
   `locks::rank::BULK_GATE` (4, strictly between `MAINTENANCE` (3) and `COMMIT` (5) / `MANIFEST`
   (6)), and direct install atomically CASes `next_sequence` (`0 -> count`) before installing the
   manifest edit (`install_bulk_load` uses `fetch_max`), preventing `RowId` collisions with
   lock-free `Txn::insert` allocations.
4. **Transparent staged-run fallback:** if a concurrent commit, backup hold, lagging `replay_from`,
   or sequence claim races during `bulk_load_write`, `bulk_load` releases the locks, streams the
   already-validated rows out of the staged `Rows` runs into WAL-logged 5,000-row MVCC batches,
   and retires the temporary files rather than failing with `WriteConflict` after consuming the
   caller's iterator.

### 2026-12-11

Hardened manifest sync failure safety and made bulk-load atomicity explicit:

1. **Poison on failed non-replayable manifest edit:** when `manifest.install_edit` returns an error
   during direct `bulk_load`, the edit may have persisted on disk even though `sync_data` returned
   an I/O error. The engine now keeps stranded run/system files unretired (whenever deletions are
   suspended) and calls `self.poison()` so no subsequent ordinary commit can reuse `load_ts` and
   be silently skipped on recovery.
2. **Explicit atomicity policy and path reporting:** added `BulkLoadMode` (`BestEffort` vs.
   `DirectOnly`), `BulkLoadPath` (`DirectAtomic` vs. `BatchedNonAtomic`), `BulkLoadReport`, and
   `bulk_load_with_mode` on `Engine` and `Database`. Callers needing all-or-nothing atomicity use
   `BulkLoadMode::DirectOnly`, which rejects ineligible tables (`Unsupported`) or concurrent races
   (`WriteConflict`) with zero rows committed; `BestEffort` (`bulk_load`) continues to fall back
   to non-atomic 5,000-row batches and reports `BatchedNonAtomic`.

### 2026-12-12

Added all-or-nothing atomic fallback mode for `COPY FROM STDIN` and unified constraint parity:

1. **`BulkLoadMode::Atomic` and `BulkLoadPath::SingleTxnAtomic`:** attempts the direct-run
   atomic manifest path (`DirectAtomic`), and on any ineligibility, active backup hold, or
   concurrent writer/manifest race falls back to a **single** WAL-logged MVCC transaction
   (`SingleTxnAtomic`) instead of 5,000-row batched commits. `COPY ... FROM STDIN` now uses
   `BulkLoadMode::Atomic`, guaranteeing PostgreSQL all-or-nothing semantics (zero committed rows on
   any parse error, constraint violation, `CopyFail`, timeout, or cancellation).
2. **Bounded COPY buffering and cancellation:** `CopyRecordParser` enforces a `16 MiB` per-row cap
   and reserves buffered bytes against `QueryMemoryPool` before allocating, and `CopyWireIter`
   enforces `statement_timeout` and `CancelRequest` across chunks.
3. **Write-path `CHECK` and `FOREIGN KEY` parity:** `Database::bulk_load_with_mode` and
   `Database::insert_rows_with_durability` enforce table `CHECK` and `FOREIGN KEY` constraints
   identically to SQL `INSERT` and `COPY` (rejecting `DirectOnly` on tables with foreign keys).

### 2026-12-23

Hardened coordination between direct `bulk_load` (`ExclusiveCommitFence`) and chunked commits
([ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)):

1. **Non-blocking `bulk_gate` yield during chunked drain:** `CommitFence::enter_exclusive_manifest`
   calls `EngineInner::try_commit_section_under_bulk_gate`; whenever a chunked commit is queued or
   publishing, it releases `bulk_gate` before running `publish_chunked_unlocked` or waiting on
   `chunked_publish` and retries, avoiding holding `bulk_gate` across heavy chunked L0 flush I/O.
2. **In-flight chunked `WalHold` exclusion:** `commit_chunked` takes a short shared `bulk_gate`
   guard while sampling `wal_pin_ts` and registering its in-flight `WalHold` (`release_at: None`),
   and direct `bulk_load` requires `!manifest.has_in_flight_wal_holds()` under both `bulk_gate`
   and `manifest`. This prevents a direct `bulk_load` from advancing WAL across a timestamp gap in
   the middle of an in-flight `KIND_TXN_CHUNK..KIND_TXN_COMMIT` span while keeping post-commit
   `WalHold`s (`release_at: Some(ts)`) non-blocking.

### 2026-12-13 — [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md)

Wraps direct-run `bulk_load` manifest installation in `CommitFence::enter_exclusive_manifest` and shares `CompiledTableConstraints` across `COPY` and `INSERT`.

### 2026-12-18 — [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)

Writes values above 4 KiB to `.blb` files during direct-run `bulk_load` and installs their `BlobEntry` records atomically in the manifest.

### 2026-12-18 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Allows direct-run `bulk_load` on tables with a `primary_key_index`, writing `Tree::Index(pk_id)` runs directly.

### 2026-12-23 — [ADR-0112](0112-pull-based-resumable-portals-and-embedded-facade.md)

Meters embedded `Database::bulk_load_with_mode` and `insert_rows_with_durability` against `QueryMemoryPool` and `statement_timeout`.
