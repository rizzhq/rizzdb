# ADR-0029 — Ordered secondary indexes as trees of the table

- **Status:** accepted
- **Created:** 2026-11-16
- **Amended by:** [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)
- **Related:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0014](0014-lsm-row-store.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0041](0041-foundation-crate-and-index-crate.md)

## Context

Transactional workloads need range and uniqueness lookups on secondary attributes (such as
the orders of one customer ordered by `(customer, created)`).
The engine currently has two index-like structures:

- the **key tree** of an LSM table (`Tree::Keys`, `crates/rizzdb-lsm/src/run.rs:63`): encoded
  primary key → owner `RowId.sequence`, versioned per entry by commit timestamp, with its own
  memtable (`KeyLogWriter`, `crates/rizzdb-lsm/src/keylog.rs`), runs, Bloom filters, flushes and
  compactions, applied synchronously in the commit's apply step (`lsm.rs:2617`) and read at
  the reader's snapshot together with the row tree from one root (`lsm.rs:2285`);
- **bitmap indexes** ([ADR-0008](0008-bitmap-index-candidate-superset.md)): asynchronous, derived representations of one NOT NULL column,
  built by a maintenance task, with a candidate-superset contract and a recheck. They answer
  equality and facet counts, not order or ranges, and cannot enforce uniqueness, because they
  are behind the commit.

Uniqueness must be decided at commit like the primary key's: at the snapshot through the
index, and against concurrent commits through the recent-change table ([ADR-0017](0017-conflict-table-and-two-horizons.md)). A derived
asynchronous structure cannot do that, so an ordered index has to be maintained with the
table, in the same apply as the key tree.

## Decision

1. **An ordered secondary index is one more tree of its table.** A table's storage holds the
   row tree, the primary-key tree and one tree per ordered index. They share the memtable
   generation (one freeze, one flush that writes a run per non-empty tree, installed in one
   manifest edit), the block cache, the compaction machinery and the root a reader loads.
   Commits write index entries in the same apply step as the key tree, under the same lock,
   at the commit's timestamp. A reader at `ts` sees every tree of one root at `ts`, so index
   and rows agree by construction, and **no recheck** against the row is needed (unlike
   [ADR-0008](0008-bitmap-index-candidate-superset.md)). The key tree stays as it is: it is the primary-key instance of the same mechanism,
   in the *unique point form* below.

   Index trees are **authority, not representations**: they share the table's `replay_from`
   and its manifest entry, have no `RepKey`, no coverage watermark and no
   `content_fallbacks` rebuild. A corrupt index run is `StorageCorrupted` for the table, as a
   corrupt row or key run is (the table's corrupt-tree fast fail applies).
2. **Entry layout.** An index over columns `(c1, …, ck)` (1 to 16 distinct live columns)
   writes, for every row, the entry key `enc(c1, …, ck) ‖ seq`. `enc` uses the order-preserving key encoding in [Storage & WAL](../internals/storage-and-wal.md),
   extended by its reserved forms: a **nullable** column's component is prefixed `0x00` (NULL;
   nothing follows) or `0x01` (present), and a **`Float64`** component is the IEEE bits
   big-endian, with only the sign bit flipped for a non-negative value and every bit flipped
   for a negative one (`F64` is canonical: one NaN, which sorts last; no `-0.0`). `seq` is the
   row's `RowId.sequence` as 8 bytes big-endian. The entry's value is the owner sequence (the
   key tree's value format, so the memtable, run and merge code is shared). Entry keys are
   unique per row, so a non-unique index needs no duplicate handling. A row's entry changes
   only when one of `c1, …, ck` changes: an update or patch that leaves them equal writes
   nothing to the tree. One that changes them writes a tombstone of the old entry and a put of
   the new, and a delete writes a tombstone.
3. **Unique indexes use the same layout.** Uniqueness is a property checked on the **prefix**
   `enc(c1, …, ck)`. A tuple with a NULL component is never a duplicate (NULLs are distinct,
   as in SQL and PostgreSQL's default). A NaN is not NULL: `F64` has one canonical NaN, equal
   to itself, so two rows with NaN in a unique `Float64` column are duplicates. Each run of an index tree builds its Bloom filter over
   the entry prefixes (the key without its last 8 bytes), so a uniqueness probe skips runs as a
   point read does. The probe seeks the merged tree to the prefix and returns the first owner
   visible at the snapshot whose entry starts with it.
4. **Uniqueness is decided like the primary key's** ([ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0017](0017-conflict-table-and-two-horizons.md)):
   - At the write (`insert`, and `update`/`update_columns` when the new row's indexed tuple
     differs from the old), against the snapshot: a visible committed owner of the prefix,
     other than a row this transaction rewrote, or an own row holding the tuple, is
     `UniqueViolation { table, index }`. Own rows are found through a per-index hash map of
     the tuples the write set holds (maintained with the write set), not by walking it.
   - At commit validation, against concurrent commits: the recent-change table also records,
     per unique index, every tuple a commit took (the new row's) or freed (the old row's), and
     a write that takes a tuple conflicts (`WriteConflict` with
     `ConflictTarget::IndexKey { index, key }`) if any commit after `read_ts` changed it.
     Without unique indexes the table records nothing new.
5. **Index deltas and the index version** (review round 1, findings 1 and 3).
   - Each table has an **`index_version`**: the catalog version of the last `CreateIndex` or
     `DropIndex` of one of its ordered indexes. A write of the table commits only if its
     snapshot's `index_version` for the table equals the latest. Otherwise validation, in the
     section, fails it with `SchemaChanged` (retryable), as the shape rule does. So every
     committed write computed its entries for exactly the index set current at its commit
     timestamp: no commit after `T0` lacks the new index's entries, and none writes entries of
     a dropped index.
   - The **old entry keys are recorded at write time.** When `update`, `update_columns` or
     `delete` reads the version it supersedes (it does so already), it stores that version's
     entry key per ordered index in the write set. This happens at the row's first touch
     only: later writes of the row see the transaction's own image, which is never recorded
     as the old entry. This happens only for tables with ordered
     indexes; for other tables the write set gains nothing. `prepare` builds the deltas
     (`IndexDelta`; none when the tuple is unchanged) from those keys and the after-image,
     without re-reading. `Applied` carries them to every storage.
   - **Replay** computes the deltas from the resolved images ([Storage & WAL](../internals/storage-and-wal.md) decision 2: replay
     reads the superseded version anyway), for the table's index set at the record's commit
     timestamp. That is the set the live commit used (first point), so recovered trees equal
     live ones.
   - `apply` stays infallible and does no I/O. It skips a delta whose index the table no
     longer holds. By the first point this cannot happen, but apply does not rely on it.
6. **Every storage implements the trees** behind `TableReader` / `ApplySink` ([Storage & WAL](../internals/storage-and-wal.md)):
   the LSM (row-primary and column-primary tables) as runs, and the reference authority as
   in-memory ordered maps (the test oracle). The insert-only columnar test authority refuses
   ordered indexes with `Unsupported`.
7. **No covering columns.** An entry holds only the indexed tuple and the owner. A read
   that needs other columns fetches the rows with the batched `multi_get`.
   Key-only reads decode the indexed columns from the entry.

## Alternatives considered

- **Ordered indexes as asynchronous representations** (the bitmap index's lifecycle). They
  would leave the commit path untouched, but they cannot enforce uniqueness and need a
  coverage protocol and a recheck for every read. The e-shop's history read must see the
  commit that just inserted the order.
- **A unique index in the key tree's point form** (`enc(tuple) → owner`, no suffix). A point
  read is cheaper than a seek. But two owners of one tuple at one timestamp cannot be
  represented, so a duplicate that arises during an online build ([Indexes & Derived Segments](../internals/indexes-and-segments.md)) is hidden by the
  newer entry, not detected. Rebuilding the tree in point form after validation would double
  the build's I/O. The prefix Bloom filter recovers most of the point read's advantage.
- **Entries keyed by the primary key instead of the `RowId`** (MyRocks, InnoDB). The engine's
  rows are addressed by `RowId` (invariant 4: stable, independent of location), and `RowId`s
  are 8 bytes against up to 16 key components.
- **Covering columns (`INCLUDE`).** They would make history and similar reads index-only.
  But they need a value format per index, they make every update of an included column write
  the index, and typical paginated point-prefix queries fetch ~20 rows. Recorded as a future
  planner extension.
- **A separate index file format** (a B+tree). It would duplicate flush, compaction, caching,
  manifest and recovery, which the LSM already has for the key tree, and [ADR-0014](0014-lsm-row-store.md) chose the
  LSM for the row store for the same reasons.

## Consequences

- `Tree` gains `Index(IndexId)`; flush, compaction, install, the manifest's LSM entry and the
  storage view become generic over the table's trees instead of the fixed pair. The run
  header carries the index id.
- A table with ordered indexes writes one more keylog entry per changed indexed tuple per
  commit; tables without them pay nothing (the apply loop iterates an empty delta list).
- Index reads are snapshot reads with no recheck. Reads of other columns cost one batched
  `multi_get` of the selected rows.
- The recent-change table grows by the unique indexes' tuples; pruning is unchanged
  (`prune_budget` counts one entry per recorded tuple).
- NULL and `Float64` components exist in index keys only; primary keys keep the key rules in [Storage & WAL](../internals/storage-and-wal.md)
  types. A unique index whose columns include every primary-key column is refused
  (`InvalidSchema`): it is unique by construction.
- Creating or dropping an ordered index makes in-flight writers of that table retry once with
  `SchemaChanged` (the `index_version` rule).
- The query planner can push an equality prefix plus one range of an index into a key range.
  Extending that prefix-scan rule to composite primary keys is left to a follow-up change.

## Amendments

### 2026-12-16 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Reuses ordered unique secondary-index trees (`Tree::Index`) as the primary-key index implementation.
