# Phase 8 — Authority interface, reference authority and lock instrumentation

- **Status:** Draft
- **Plan section:** [P1 plan](../p1-plan.md), Phase 8
- **ADRs:** 0013 (accepted with this spec), 0020 (identity part), 0017 (recent-change table,
  single horizon until Phase 10), 0019 (instrumentation only)

## Goal and exit criteria

Put every authoritative read and write behind the `Authority` trait (ADR 0013), keep the P0
version map as the reference authority, validate the trait with a second, columnar
implementation, move commit validation off the row store, and measure lock holds.

1. The engine names no authority type outside its construction: commit apply, reads,
   representation builds, GC and the query fallback go through `Authority`.
2. All P0 tests pass unchanged in what they assert.
3. A test-only in-memory **append-only columnar authority** passes the model differential
   suite on insert-only histories, the same suite the reference authority passes.
4. Commit validation uses the **recent-change table**; a property test shows it decides every
   conflict exactly like the P0 checks (`changed_after`, `key_changed_after`) on random
   histories.
5. `Engine::lock_stats()` reports, per lock, a hold-time histogram, the maximum hold and the
   maximum work per hold; the L1 latency run prints them.

## Scope

**In:** the trait (Phase 8 shape), a `Catalog` split from the per-table data, the reference
authority, the recent-change table with the single P0 horizon, the columnar test authority
selected by configuration, `ColumnId` semantics (ADR 0020), lock instrumentation.

**Out:** durability through the trait (Phase 13: today's `DurableState` checkpoint and
recovery stay), two horizons and the pin policy (Phase 10), synchronous representations
(Phase 11), a persisted `storage` option (Phase 9/15: format change), the work bound itself
(Phase 10).

## Design

### Stable column ids (ADR 0020)

ADR 0020 makes `ColumnId` an index into an **append-only slot list**: `TableDef.columns` never
removes or reorders a slot; Phase 16's `DROP COLUMN` marks a slot dropped and later rows hold
`Null` there. Today's row layout and codecs already satisfy this; Phase 8 only documents it on
`TableDef` and `ColumnId` and adds a test that no code path reorders or removes slots.

### Catalog and tables

`VersionStore` splits into:

```rust
pub(crate) struct Catalog {            // the P0 catalog history, unchanged
    tables: Vec<CatalogEntry>, projections: Vec<ProjectionEntry>, indexes: Vec<IndexEntry>,
}
pub(crate) struct Store {              // behind the existing store RwLock (now a catalog lock)
    pub catalog: Catalog,
    pub tables: BTreeMap<TableId, Arc<dyn Authority>>,
}
```

Readers take the store lock only to resolve the catalog and clone the table's
`Arc<dyn Authority>`; authority methods synchronize internally (ADR 0013: `&self`). The store
lock is no longer held across row work.

### The trait (Phase 8 shape)

```rust
pub trait Authority: Send + Sync {
    /// `[lower, applied_through]`; `lower` never above the GC horizon.
    fn coverage(&self) -> SnapshotInterval;
    /// Allocates the next `RowId.sequence` (never reused).
    fn allocate_sequence(&self) -> u64;
    /// Rejects mutations this authority cannot apply (prepare step, before the WAL write).
    fn check(&self, op: &MutationOp, row_id: RowId) -> Result<()>;
    /// Applies one table's mutations of a commit, in commit order. Infallible.
    fn apply(&self, commit_ts: Timestamp, mutations: &[&RowMutation]);
    /// Reads at a covered snapshot.
    fn get(&self, ts: Timestamp, id: RowId) -> Option<Row>;
    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Option<(RowId, Row)>;
    fn scan(&self, ts: Timestamp) -> Vec<(RowId, Row)>;                    // RowId order
    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Vec<(RowId, Row)>; // key order
    /// GC at `horizon`.
    fn prune(&self, horizon: Timestamp) -> GcStats;
    // Transitional (replaced in the phase named):
    /// Retained versions per row at `horizon` (index keep-sets; Phase 11 per-row prune).
    fn retained_at(&self, horizon: Timestamp) -> Vec<(RowId, Vec<(Timestamp, Option<Row>)>)>;
    /// One version per live row at recovery (Phase 13 component recovery).
    fn restore(&self, id: RowId, commit_ts: Timestamp, row: Row);
    /// Tests and measurements.
    fn latest(&self) -> Vec<(RowId, Timestamp, Row)>;
    fn version_count(&self) -> usize;
    fn key_count(&self) -> usize;
}
```

Returning rows by value is cheap (`Row` is an `Arc`); streaming (`BatchStream`) arrives with
Phase 12's columnar results.

### Reference authority

`RefAuthority` = the P0 `TableVersions` (version chains, key map, `next_sequence`) behind one
`RwLock` per table, with the P0 algorithms moved unchanged (`committed_at`, `visible`,
`scan_key_range`, `gc`, `retained_at`, `restore_row`). `check` accepts everything. It is the
production authority until Phase 13 and the reference afterwards.

### Recent-change table (ADR 0017, single horizon)

```rust
pub(crate) struct ConflictTable {
    rows: HashMap<(TableId, RowId), Timestamp>,     // last commit_ts per row
    keys: HashMap<(TableId, Value), Timestamp>,     // last commit_ts per primary key
    by_ts: VecDeque<(Timestamp, Vec<Entry>)>,       // for pruning in commit order
}
```

- Owned by the commit section (inside the commit mutex), so it needs no lock of its own.
- **Write:** at commit apply, for each mutation: the row's entry, and the key's entry: for a
  put the new row's key; for a delete the key of the row deleted, which the transaction
  recorded when it read the row (`WriteOp::Delete` gains the key).
- **Validate:** an update or delete of row `r` conflicts if `rows[r] > read_ts`; an insert of
  key `k` conflicts if `keys[k] > read_ts`. A missing entry means "no change after the
  horizon", and every live transaction's `read_ts` is at or above the horizon (it is pinned),
  so no conflict is missed.
- **Prune:** GC drops entries with `commit_ts <= horizon` (oldest first, from `by_ts`).
- **Recovery:** starts empty; after recovery no transaction is older than the recovered
  `visible_ts`.
- Equivalence with P0: P0's `key_changed_after` is "any row that ever held `k` has a version
  after `read_ts`". A row that held `k` changes only by a put (with key `k`: updates keep the
  key) or a delete (recorded with `k`), so the table records exactly those events.

### Columnar test authority

`AppendOnlyColumnar` (in `nexdb-txn`, test support, selected by
`EngineConfig::columnar_tables: Vec<String>`, documented as test-only and not persisted:
recovery must use the same configuration):

- typed column chunks (`nexdb_core::Column` per table column, `Dict` for text over an
  append-only dictionary), a `RowId` vector and a `commit_ts` vector, one `RwLock`;
- a key map `key → RowId`;
- `check` rejects updates and deletes with the new `Error::Unsupported { message }`, raised in
  the prepare step, before the WAL write;
- reads at `ts` take rows with `commit_ts <= ts`, rebuilding `Row`s from the columns;
- `prune` does nothing (no old versions); `retained_at` returns each row's single version.

### Lock instrumentation (ADR 0019, measurement only)

- `nexdb_txn::locks`: a `LockClass` enum (`Commit`, `Store`, `Authority`, `Projection`,
  `Index`, `Registry`, `Subscription`) and `LockStats` per class: count, total, max, and a
  log2 histogram of hold times in microseconds, plus the maximum work per hold.
- Timed guard wrappers around the `sync` helpers (`lock`, `read`, `write`) record the hold time
  on drop; code that does batch work under a lock reports its item count on the guard
  (`guard.work(n)`), today GC rows, index keep-set rows and checkpoint rows.
- Under `--cfg loom` the wrappers record nothing.
- `Engine::lock_stats() -> Vec<(LockClass, LockStatsSnapshot)>`; the bench's latency run prints
  them.

## Test plan

- Existing suites unchanged (exit criterion 2).
- Differential: the model history suite runs with `columnar_tables = ["items"]` on insert-only
  histories (`HistoryConfig::insert_only`, no extra random draws when false), and with the
  reference authority on the same histories (exit criterion 3).
- Conflict-table equivalence: random histories, every commit validated both ways (P0 checks
  kept in the test, the table in the engine) (exit criterion 4).
- `Error::Unsupported` for update and delete on the columnar test authority; nothing reaches
  the WAL.
- Lock stats: unit tests for the histogram; the latency run prints them (exit criterion 5).

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. The recent-change table lands in Phase 8 (with the single horizon), because the columnar
   authority cannot answer `changed_after` cheaply and validation must leave the row store
   before a second authority exists.
2. The columnar authority's selection is a test-only configuration, not a persisted table
   option, until a format change (Phase 9) can carry it.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-8/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Catalog split, `Authority` trait, `RefAuthority`, engine through the trait | Exit criteria 1, 2 | — | Pending | |
| 2 | Recent-change table, `WriteOp::Delete` with key, equivalence test | Exit criterion 4 | 1 | Pending | |
| 3 | Append-only columnar test authority, `Error::Unsupported`, insert-only differential | Exit criterion 3 | 1, 2 | Pending | |
| 4 | Lock instrumentation and latency-run output | Exit criterion 5 | 1 | Pending | |

## Implementation notes

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
