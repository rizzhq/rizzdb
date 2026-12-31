# ADR-0005 — Snapshot isolation with first-committer-wins

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0059](0059-tables-without-a-primary-key-via-optional-tree.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0102](0102-unified-transaction-write-overlay-for-spilled.md)
- **Related:** [ADR-0003](0003-single-commit-sequencer.md), [ADR-0006](0006-snapshot-registry-and-gc-horizon.md), [ADR-0007](0007-column-segments-with-delta-merge.md), [ADR-0008](0008-bitmap-index-candidate-superset.md)

## Context

Snapshot isolation is the initial isolation level, leaving full serializability as a separate
future extension. The reference model and the engine must implement exactly the same rule, so it
must be precise. That includes primary keys and how a transaction sees its own writes on
every access path.

## Decision

### Visibility and conflicts

- Each transaction reads from `Snapshot.read_ts`, pinned at `begin` ([ADR-0006](0006-snapshot-registry-and-gc-horizon.md)), plus its own
  uncommitted writes (read-your-writes).
- At commit, the transaction **aborts with `WriteConflict`** if any `RowId` in its write set has
  a committed version with `commit_ts > read_ts`.
- Read-only transactions never abort and do not enter the commit section.
- Write skew is **allowed** and covered by tests that assert it can happen, so a later change
  to serializable is visible as a deliberate semantic change.
- Aborts are final. The engine does not retry automatically. Callers retry.

### Primary keys

- The PK map `key -> RowId` is versioned like row data.
- An insert whose key is visible in the transaction's **overlaid view** (the committed state at
  `read_ts` plus its own write set) fails immediately with `DuplicateKey`. A key the
  transaction itself deleted is not visible, so it can be inserted again.
- An insert fails at commit with `WriteConflict` if any row holding that key has a version
  committed after `read_ts` (insert, update or delete). Two concurrent inserts of the same key:
  the first committer wins.
- Storage-level `update` never changes a primary key; it fails with `PrimaryKeyChanged`.
  Changing a key is a delete plus an insert performed by the caller (later the SQL layer),
  which gives a **new `RowId`**.
- Delete followed by re-insert of the same key in one transaction produces a new `RowId`
  as well.

### Read-your-writes on every access path

- Representations (row store, column projection, bitmap index) contain only committed data.
- The executor applies one **write-set overlay** on top of any access path: rows whose
  `RowId` is in the transaction's write set are removed from the access path's output, and
  the write set's current versions (excluding deletes) are evaluated against the predicate
  and added.
- The overlay is the same code for all access paths, so forced-path differential tests also
  hold inside read-write transactions.

### Testability

- Concurrent tests record for each transaction its `read_ts`, reads and results, write set,
  outcome (commit, abort reason) and `commit_ts`. The reference model recomputes the expected
  outcome of every commit and the expected result of every read from that record.

## Alternatives considered

- **First-updater-wins with row locks:** detects conflicts earlier, but adds lock management
  and waits, with the same anomalies.
- **Serializable (SSI):** requires read-set and predicate tracking. Deferred.
- **Read committed:** easy to add later as a per-statement snapshot. Not needed for the
  experiment.
- **Reusing the `RowId` on delete plus re-insert:** saves IDs, but makes "same row" ambiguous
  for conflict detection and secondary representations.

## Consequences

- Validation needs only the write set and the newest committed timestamp per row and per key.
- Long transactions with many writes have a higher abort rate under contention, which is
  measured.

## Amendments

### 2026-11-01

- The write-set overlay lives in the transaction's access methods (row scan, range scan, point
  lookup, projection scan, index lookup). Each uses the path's narrowing predicate as the
  overlay's `keep`, and the query executor always re-evaluates the full filter on their output.
  This replaces "the executor applies one overlay". The forced-path differential
  checks that every path agrees with the transaction's own writes.

### 2026-11-26

Changes from the initial decision:

- Validation reads an in-memory recent-change table (`ConflictTable`), not committed versions in the row store ([ADR-0017](0017-conflict-table-and-two-horizons.md)).
- "Read-only transactions never abort" no longer holds without qualification: a read-only snapshot can be revoked under the retention budget and a read-write one expires (`SnapshotTooOld`) ([ADR-0017](0017-conflict-table-and-two-horizons.md)).
- The primary key is a composite encoded `Key`; unique ordered indexes add `UniqueViolation` and their own conflict key space ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md) decision 4).
- The column projection is no longer an access path ([ADR-0035](0035-resident-projections-retired.md)).
- Still holds: snapshot isolation with first-committer-wins, `WriteConflict`, `DuplicateKey`, `PrimaryKeyChanged`.

### 2026-12-11 — [ADR-0059](0059-tables-without-a-primary-key-via-optional-tree.md)

Allows keyless multiset tables (`0` primary-key columns) using `RowId` FCW conflict detection without primary-key uniqueness checks.

### 2026-12-12 — [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

Extends Snapshot Isolation read-your-writes and FCW `40001` conflict detection to transactional DDL via `StagedCatalog`.

### 2026-12-15 — [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md)

Adds pessimistic row/table locks (`FOR UPDATE`/`FOR SHARE`, `UPDATE`/`DELETE`, deadlock detection, and fresh-snapshot retry) ahead of FCW validation.

### 2026-12-18 — [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

Enforces primary-key uniqueness through each keyed table's catalog-owned ordered unique index (`Tree::Index(pk_id)`).

### 2026-12-23 — [ADR-0102](0102-unified-transaction-write-overlay-for-spilled.md)

Encapsulates in-memory and spilled uncommitted writes behind `WriteOverlay` so read-your-writes holds uniformly for spilled transactions.
