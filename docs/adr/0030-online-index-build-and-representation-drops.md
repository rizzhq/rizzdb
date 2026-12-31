# ADR-0030 — Online index build, and dropping indexes and projections

- **Status:** accepted
- **Created:** 2026-11-16
- **Amends:** [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0012](0012-catalog-ddl-and-manifest.md), [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0020](0020-stable-column-ids-and-schema-evolution.md), [ADR-0024](0024-narrow-table-storage-traits.md)
- **Amended by:** [ADR-0035](0035-resident-projections-retired.md), [ADR-0037](0037-change-driven-storage-policy.md), [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)
- **Related:** [ADR-0019](0019-lock-hold-invariant.md), [ADR-0022](0022-persisted-representations.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md)

## Context

`CREATE INDEX` on a table of millions of rows cannot run in the drained DDL section: the
section blocks every commit ([ADR-0023](0023-group-commit-and-watermarks.md)), and [ADR-0019](0019-lock-hold-invariant.md) bounds the work done under any lock
hold. The build must be online. Commits continue while the index is filled, and an index
larger than memory is written as runs without holding it in memory.

A unique index adds a validation problem. Rows committed before the index existed were never
checked, and rows committed during the build cannot be checked against an index that is not
yet complete. Something has to prove, once, that the finished index has no duplicate, and
from then on every commit must be checked.

P1 has no drops. an earlier revision refused `DROP COLUMN` of a referenced column (`ColumnInUse`) because
neither `DROP INDEX` nor `DROP PROJECTION` existed (P1 decision log row 22, flagged for the P1
review). an earlier revision retires projections, so it needs a way to remove them.

## Decision

1. **States.** An ordered index is `Building` from its `CreateIndex` record at `T0`, then
   `Ready` from its `IndexReady` record at `T1 > T0`, or it ends with a `DropIndex` (a failed
   build or a user's drop). The catalog records `T0`, `T1` and the drop at their catalog
   versions. A snapshot uses an index for reads only if its catalog version shows it `Ready`.
   Otherwise index reads answer `NotCovered`, and the automatic planner falls back to the
   table.
2. **Write-only from `T0`.** From the `CreateIndex` commit on, in the DDL's drained section
   (`ApplySink::index_added`), every commit of the table writes the index's entries ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md)
   decision 2), including during recovery's replay. No read uses the tree yet.
3. **Backfill at entry timestamp `T0`.** A maintenance step of the table scans the table at a
   snapshot `S ≥ T0` (normally the current one, or a new one when a build restarts after a
   crash) and writes one entry per visible row, **all at timestamp `T0`**. Every change after
   `T0` is already in the tree's newer sources (decision 2), and those carry timestamps above
   `T0`. So the backfilled entries are older than every write-only entry of the same key, and
   the merge resolves them correctly whatever `S` is. The scan produces sorted chunks within a
   memory bound, spills them as temporary run files, and merges them into the runs of the
   tree's **last level**. While the index is `Building`, compactions of its tree do not write
   the last level and **drop no tombstone** (review round 1, finding 2). With the last level
   reserved and empty, `at_base` (`crates/rizzdb-lsm/src/compact.rs:132`) would otherwise call
   an upper run base and elide a tombstone at `c > S` of a tuple the scan saw at `S`, leaving
   the backfilled entry visible after the install. Shadowed versions are still dropped; a
   tombstone is never elided before the install. The compaction picker skips the level above
   the reserved one, whose output level it is, so the building tree's upper level grows by the
   build's write volume instead of looping. The runs are installed in one manifest edit that also sets the tree's
   persisted state to `Backfilled`. Temporary files are not in the manifest: a crash leaves
   them to the orphan scan.
4. **Completion flag, flipped in the commit section.** After the install, the builder holds
   the commit section for an O(1) step. It sets the table's `complete(i)` flag and notes `F`,
   the last assigned commit timestamp. A transaction's uniqueness probe ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md) decision 4)
   records whether it ran with `complete(i)` set. **Every** commit's validation (not only a
   commit whose catalog version is stale) checks each write that takes a tuple of a unique
   index `i`. If `complete(i)` is now set and the write's probe ran before it, the commit fails
   with `SchemaChanged` (retryable). Writes that take no tuple of `i` are not affected. A
   snapshot whose catalog lacks `i` cannot reach this check: [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md)'s `index_version` rule
   has already refused it. The recent-change table records `i`'s tuples from `T0` on.
5. **Validation, once.** For a unique index, the builder waits until `visible_ts ≥ F`, then
   scans the complete tree at `V = visible_ts` for two visible entries with one non-NULL
   prefix. Every commit at or below `F` is in `V`'s view. Every commit after `F` was checked
   against the complete index or refused. A duplicate fails the build: the builder commits
   `DropIndex` and records the reason (`UniqueViolation`) for `Engine::wait_index_ready`.
6. **Ready.** The builder commits `IndexReady { index }`, a DDL record in a drained section
   with a catalog version, after the validation. Non-unique indexes skip decision 5. After a
   crash, recovery reopens a `Building` index in its persisted state. `Backfilled` resumes at
   decision 4, and anything else restarts the backfill at a new snapshot.
7. **Drops.** `drop_index` (bitmap or ordered) and `drop_projection` are DDL records
   (`DropIndex`, `DropProjection`) in a drained section, and a drop of an ordered index bumps
   its table's `index_version` ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md) decision 5). From the drop on, the representation is
   gone for every snapshot, older ones included (review round 1, finding 5):
   - a read checks the **latest** catalog, or the table's tree set, not only the snapshot's
     list, and answers `NotCovered`. The planner falls back to the table, so results stay
     correct;
   - a read already open keeps its root (`ChunkedRead` holds it), so it finishes on the trees
     it started with;
   - a uniqueness probe of a dropped index is skipped (the write cannot commit anyway: the
     drop's `index_version` refuses it).

   The table stops writing the tree. Its runs or files leave the next manifest install and
   are deleted when no root references them (the existing retirement path). `ColumnInUse`
   counts only representations that are not dropped. Index and projection ids are never
   reused.

## Alternatives considered

- **Build inside the drained section.** It is simple, but it stops every commit for the
  build's duration and breaks [ADR-0019](0019-lock-hold-invariant.md)'s work bound.
- **Backfill entries at their row versions' timestamps.** Exact for every snapshot, but a
  row updated after `T0` without touching the indexed columns has no write-only entry and a
  version newer than `T0`. Its backfilled entry would then sit below an older one, breaking
  the merge's newest-source-first rule, and a restarted build would need the timestamps of
  versions the horizon may have pruned. `T0` is enough because no snapshot below `T1` reads
  the index.
- **PostgreSQL's `CREATE INDEX CONCURRENTLY` passes** (wait for older transactions, then a
  second validation pass over rows changed meanwhile). The completion flag makes one
  validation pass sufficient. The cost is that writers whose probe predates it retry with
  `SchemaChanged`.
- **A final duplicate check of recent changes inside the drained section.** Bounded only by
  the write rate during validation, so it can violate [ADR-0019](0019-lock-hold-invariant.md) under load.
- **Dropped representations stay readable for older snapshots until the horizon passes.**
  This is exact, but every representation would need a retirement horizon of its own. With
  `NotCovered` and the planner's fallback, older readers get correct results through the
  table, at the cost of a slower read for them.

## Consequences

- `CREATE INDEX` returns at `T0`. Callers wait for `Ready` (or the failure) with
  `Engine::wait_index_ready`. Until then, queries run as if the index did not exist.
- Writers of a table see at most one `SchemaChanged` per in-flight transaction at a create or
  drop of an ordered index (`index_version`), and, for a unique index, writers that take one
  of its tuples see one more at the flag flip. The bench and model retry it as they retry
  conflicts.
- The manifest's LSM entry records each index tree's state, so a database written by this
  phase is a new format generation.
- `DROP COLUMN` of a column that an index or projection referenced works after their drop.
  the earlier retirement of projections uses `drop_projection`.
- A build that cannot finish (for example, an `Io` error in its scan) leaves the index
  `Building` and retries with the storage task's backoff. It never blocks commits.

## Amendments

### 2026-11-26

Changes from the initial decision:

- `drop_projection`, `DropProjection` and the projection half of `ColumnInUse` (decision 7) are deleted; only `drop_index` remains ([ADR-0035](0035-resident-projections-retired.md) decisions 1 and 5).
- The build is an engine-side state machine with its own task (`StorageTask::Build`, `build_step`), not a maintenance step of the table (P2 decision log row 17).
- Before the install, a flushing checkpoint raises the table's `replay_from` to `T0` ([ADR-0037](0037-change-driven-storage-policy.md) implementation note).

### 2026-11-29 — [ADR-0041](0041-foundation-crate-and-index-crate.md)

The online build of an ordered index and the replay of its deltas stay in the engine
(`crates/rizzdb-txn/src/build.rs`, `recovery.rs`); the entry encoding they use (`OrderedIx`) and
the deltas (`IndexDelta`, `replay_deltas`) are `rizzdb_index::ordered` since the earlier I4,
unchanged ([ADR-0041](0041-foundation-crate-and-index-crate.md) decisions 3 and 4).

### 2026-12-10

Amends decision 5 and Consequences for permanent non-retryable ordered-index build errors (e.g.
`StorageCorrupted`, excluding concurrent `UnknownIndex` / `UnknownTable` drop races):
- Adds `CatalogChange::IndexFailed { index, reason }` (WAL / `.sys` catalog change tag `10`) and
  `Error::IndexBuildFailed { index, reason }`.
- When `build_step` encounters a permanent `!retryable` failure, it records the exact in-session
  `Error` in `build_failures` and commits `CatalogChange::IndexFailed` in a drained DDL section,
  detaching the failed index tree from the table (`ApplySink::index_dropped`, bumping
  `Catalog::index_version`, and excluding failed indexes from `Catalog::ordered_indexes_of`) so
  subsequent commits do not write uncompactable index deltas while keeping the index definition in
  the catalog until `drop_index` (or `drop_table` / `truncate_table`, where `truncate_table` drops
  the failed index without recreating it on the replacement table).
- Across checkpoints, crashes, and `Engine::open`, recovery detaches any leftover tree of a failed
  ordered index, `start_index_builds` does not restart the failing build, reads return `NotCovered`
  for automatic table fallback, `wait_index_ready` immediately returns `Error::IndexBuildFailed`,
  and `drop_index` removes the failed definition and releases its name and `ColumnInUse`.

### 2026-12-12

Amends Consequences for the SQL layer (`CREATE [UNIQUE] INDEX`, embedded `Connection` and
`pgwire`):
- The engine-level `create_ordered_index` API continues to return at `T0` and build online without
  blocking commits, but SQL `Statement::CreateIndex` now waits synchronously via
  `Engine::wait_index_ready` (polling in 50 ms cooperative-cancellation slices) before returning
  `SqlResult::Ddl`.
- If validation finds duplicates (`Error::UniqueViolation` / `SQLSTATE 23505`), fails permanently
  (`Error::IndexBuildFailed`), or is cancelled/timed out, SQL cleans up any non-dropped incomplete
  index via `drop_index` and returns the error directly from `CREATE [UNIQUE] INDEX`.
- Once SQL `CREATE UNIQUE INDEX` returns `Ok`, the index is `Ready` and immediately enforces
  uniqueness on the next statement with zero race window.

### 2026-12-12 — [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

Allows `CREATE INDEX` and `DROP INDEX` inside explicit transactions with savepoint rollback.

### 2026-12-13 — [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md)

Routes synchronous autocommit index DDL through `run_autocommit_ddl` while keeping `create_ordered_index` asynchronous at `T0`.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Builds and drops Bitmap, JsonBitmap, and Fulltext indexes as manifest-registered `.seg` segment sets with deferred file retirement.

### 2026-12-18 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Forbids standalone `DROP INDEX` on a table's `primary_key_index` outside atomic `DropTable` batches.

### 2026-12-23 — [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)

Replaces derived-index boolean build flags with retryable `BuildState::{Live, ActiveScan, PendingRetry}` gated by `CloseState::enter()`.
