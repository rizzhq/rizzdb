# Phase 21 — Narrow `Authority`; streaming and batched reads

- **Status:** Draft
- **Plan section:** [`docs/p2-plan.md#phase-21--narrow-authority-streaming-and-batched-reads`](../p2-plan.md)
- **ADRs:** [0024](../adr/0024-narrow-table-storage-traits.md) (new, Proposed; supersedes two
  rules of 0013); relies on 0019 (lock-hold invariant), 0023 (publish step) and 0016
  (maintenance priority); 0013 gets an amendment note on acceptance
- **Problems:** architecture review P3 (wide `Authority`, `lsm_tables` bypass, O(tables) apply,
  row-at-a-time reads) and P10 (LSM read path); P2 decision log row 8 (catalog `Arc` snapshot)
- **Size:** L

## Goal and exit criteria

The engine reaches table storage through narrow traits and one registry. A commit's apply costs
O(tables touched). The LSM reads in batches and decodes lazily. Full scans stream their
results.

1. **Traits.** `Authority` is deleted. `TableReader`, `ApplySink`, `DurableComponent` and `Gc`
   (ADR 0024), plus the optional `TableStorage` and the test-only `TableProbe`, have the
   signatures below. The reference, LSM and columnar authorities implement them;
   `FaultyAuthority` implements only `TableReader` and `ApplySink`. Every method of today's
   trait has the destination in the [method table](#where-every-authority-method-goes).
2. **No bypass.** `EngineInner::lsm_tables`, `TableAuthority`, `lsm_list`, `lsm_of`,
   `lsm_table` and `admit_lsm_write`'s typed lookup are gone. `rg -w
   'lsm_tables|TableAuthority|lsm_of|lsm_list'` over `crates/` finds nothing, and
   `LsmAuthority` is named only in `lsm.rs`, `lsm/` and `open.rs`. Engine calls of
   `TableProbe` stand only on lines marked `// probe:`, checked by `check-disallowed.sh`.
3. **Touched-only apply.** A commit calls `ApplySink::apply` exactly once per table it
   mutates and never for another table. DDL calls none. This is tested by counting applies
   with 1 and 200 tables. The publish-step invariants P1–P7 [below](#publish-step-invariants)
   hold, checked by the model differential, the crash loop and loom.
4. **Catalog snapshot.** `RwLock<Store>` and `LockClass::Store` are gone. The catalog and the
   table registry are one immutable `CatalogSnapshot`, published through a `RootCell`. A
   `Txn` loads it once at begin and takes no catalog lock afterwards. A loom model shows that a
   reader resolves a new table if and only if its snapshot is at or above the DDL.
5. **LSM read path.** Lazy decoding of entries-format blocks; a sorted, batched `multi_get`;
   `key_range` without per-key row-tree point reads; block reads into caller buffers. The
   measured criteria follow, all `lsm-reads --rows 1000000 --ops 20000` on `SimVfs` (decision
   log row 4), on the gateway host (`c3-standard-4-lssd`), post-phase median of three runs
   against the pre-phase run (see [Measurement](#measurement)):

   | Operation (lsm-reads, LSM) | Phase 18 baseline (median) | Criterion |
   | --- | --- | --- |
   | key range of 100, blocks per op | 91.8 | ≤ 10 |
   | key range of 100, warm p50 | 134 µs | ≤ 0.5 × pre |
   | point by RowId, cold p50 | 31.0 µs | ≤ 0.8 × pre |
   | point by key, cold p50 | 36.7 µs | ≤ 0.8 × pre |
   | point by RowId / by key, warm p50 | 2.2 / 5.8 µs | ≤ 1.1 × pre (no regression) |
   | RowId range of 10 000, warm p50 | 3.34 ms | ≤ 1.1 × pre (no regression) |
   | multi_get of 100 RowIds (new), warm p50 | — | ≤ 0.5 × "100 gets by RowId" (new) in the same run |

6. **Streaming.**
   - `Txn::table_columns` and `Txn::rows` return batch streams, and the `Reader` trait has
     them.
   - `nexdb_query::execute` consumes `Scan::TableColumns` and `Scan::RowFull` batch by batch.
     Aggregates hold one batch plus the group state; a `LIMIT` without `ORDER BY` stops
     reading once it has enough rows.
   - `scan_table_columns` remains as the stream collected into one `Batch`.
   - A counting test shows that an aggregate over 100 000 rows never holds more than one
     stream batch.
   - Streamed and collected results are equal, by a property test.
7. **No regression and e-shop effect** (gateway host, `eshop` on NVMe, post median of three
   against pre):
   - facet p50 ≤ 0.7 × pre;
   - history p50 ≤ 0.8 × pre;
   - ops/s ≥ pre;
   - no operation's p50 above 1.1 × pre;
   - `latency --storage lsm --seconds 60`: commit p50 ≤ 1.1 × pre;
   - `eshop-analytics` Q2 and Q3 warm ≤ 1.05 × pre.
8. **Correctness:**
   - the full definition of done, including loom and `NEXDB_LSM_TINY`;
   - the model differential with the new read operations;
   - the crash loop, 200 seeds per storage in a `release-checked` campaign, with multi-table
     workloads and a cold table;
   - the work bound for the new chunked reads.

## Scope

**In:** exits 1–8, ADR 0024, the gateway suite `reads`.

**Out:**
- **Partial-column updates** (stock decrement without rewriting the product row). This is
  Phase 22 in the plan (with the WAL record change and its ADR). The Phase 18 results'
  emulation table names "21" for checkout and price_stock; that is a slip for 22, and checkout
  and price_stock keep their full-row rewrites in this phase.
- **Composite keys and key encoding** (Phase 22). `key_range` takes today's `KeyRange` over
  one `Value`.
- **Column format v2, vectorized decode, the no-merge fast path** (Phase 25). The columnar
  merge (`colscan`) only gains the chunk position it reports.
- **Streaming `ResultSet` to the caller, and streaming index or projection scans.** Index
  results are bounded by the bitmap; projections retire in Phase 25.
- **Parallel apply** (ADR 0023 alternatives), an LSM read-ahead or prefetch, `io_uring`.
- **Facet dirtiness** (Phase 24).
- **Owned sessions** (Phase 26). Streams borrow the `Txn`.

## Design

### Where every `Authority` method goes

| Today (`Authority`) | Phase 21 | Notes |
| --- | --- | --- |
| `coverage` | `TableReader::lower` + engine `visible_ts` | Upper bound is `visible_ts` (ADR 0024 decision 3); `Engine::coverage(t)` composes them |
| `schema_changed` | `ApplySink::schema_changed` | Freezes at its `ts` argument (today it freezes at `applied`, which equals `ts` there) |
| `checkpoint_installed` | `DurableComponent::checkpoint_installed` | |
| `allocate_sequence` | `ApplySink::allocate_sequence` | |
| `supports_updates` | `ApplySink::supports_updates` | |
| `admit_write` | `ApplySink::admit_write` | The engine's stall rule moves onto `TableStorage` (below) |
| `apply` | `ApplySink::apply` | Only non-empty slices |
| `get` | `TableReader::get` | |
| `get_by_key` | `TableReader::get_by_key` | |
| `key_owner` | `TableReader::key_owner` | |
| `scan_chunk` | `TableReader::scan(.., Projection::Rows, None)` + `next_chunk` | `Txn::scan_chunk` stays as a wrapper |
| `scan` (default) | free fn `read_all(&dyn TableReader, ts, batch)` | |
| `scan_key_range` | `TableReader::key_range` | Chunked cursor instead of a `Vec` |
| `column_scan` | `TableReader::scan(.., Projection::Columns, filter)` | `ColumnScan` and `ColumnChunk` merge into `ChunkedRead` and `ReadChunk` |
| `prune` | `Gc::prune` | |
| `retained_bytes` | `Gc::retained_bytes` | |
| `live_bytes` | `Gc::live_bytes` | |
| `retained_values` | `Gc::retained_values` | `RetainedBatch::applied_through` is `ApplySink::applied_through` (still exact for `dirty_since`, see note) |
| `component` | `DurableComponent::component` | |
| `needs_write` | `DurableComponent::needs_write` | |
| `begin_checkpoint` | `DurableComponent::begin_checkpoint` | LSM `debug_assert_eq!(applied, ts)` becomes `applied <= ts` |
| `write_checkpoint` | `DurableComponent::write_checkpoint` | |
| `installed` | `DurableComponent::installed` | |
| `end_replay` | `DurableComponent::end_replay` | |
| `latest` (default) | `TableProbe::latest` | Unpinned; tests only |
| `version_count` | `TableProbe::version_count` | Also `Engine::version_count` (bench) |
| `key_count` | `TableProbe::key_count` | |
| `changed_after` | `TableProbe::changed_after` | Debug cross-check in the sequence step (`// probe:`) |
| `key_changed_after` | `TableProbe::key_changed_after` | Same |
| — (`lsm_tables` inherent calls) | `TableStorage` | See [bypass sites](#every-lsm_tables-bypass-and-its-replacement) |
| — (LSM test hooks) | `TableProbe::lsm() -> Option<&dyn LsmProbe>` | |

Note on `retained_values`: an index row's `dirty_since` is the timestamp of a commit that
touched the table. That commit is reflected in the keep-set if and only if it is at or below
the table's last applied commit. So the prune rule `since > captured` (index.rs) keeps its
meaning with a non-dense `applied_through`.

The private struct `authority::DurableComponent` (the full-state durability cell) is renamed
`FullStateDurability`, to free the name.

### Types and interfaces

All in `crates/nexdb-txn/src/table.rs` (new; `authority.rs` keeps `Applied`, `Prev`,
`CheckpointTicket`, `ComponentFiles`, `RetainedValues`, `RetainedBatch` and the full-state
helpers). They are `pub` and re-exported, as `Authority` is today, except `TableStorage` and
`LsmProbe`, which are `pub(crate)`.

```rust
/// Which columns a read returns (ADR 0024 decision 1).
#[derive(Clone, Copy, Debug)]
pub enum Projection<'a> {
    /// Whole stored rows (the caller conforms them to its definition, Phase 16).
    Rows,
    /// `columns` of `def` (the reader's definition), in this order, as a `Batch`. Stored rows
    /// of older shapes read missing slots as the slot's default (`Row::slot`). The storage
    /// may skip decoding every other column.
    Columns { def: &'a TableDef, columns: &'a [ColumnId] },
}

/// Rows of one read, in the projection's shape; ascending `RowId` unless stated.
#[derive(Debug)]
pub enum Fetched {
    /// `Projection::Rows`: each visible row with the commit timestamp of its version.
    Rows(Vec<(RowId, Timestamp, Row)>),
    /// `Projection::Columns`: `row_ids` and one column per requested column.
    Columns(Batch),
}

/// A `RowId` range (`RowIdRange::all()`, `RowIdRange::after(id)`), bounds on `sequence`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowIdRange {
    pub after: Option<RowId>,   // exclusive lower bound
    pub until: Option<RowId>,   // inclusive upper bound
}

/// One chunk of a chunked read (replaces `ColumnChunk` and the chunk part of `RowChunk`).
#[derive(Debug)]
pub struct ReadChunk {
    pub fetched: Fetched,
    /// `scan`: the last row chain the chunk examined (`None` if none); a stream overlays own
    /// writes up to it (see "Streaming"). `key_range`: always `None` (key order).
    pub examined_through: Option<RowId>,
    /// Rows may follow.
    pub more: bool,
}

/// A chunked read at one snapshot. Holds no engine lock between calls (ADR 0019).
pub trait ChunkedRead {
    /// Examines at most `max` row chains (`scan`) or keys (`key_range`) under at most one
    /// lock hold of the table and returns the visible rows among them that pass the filter.
    /// An empty `fetched` with `more == true` is legal.
    ///
    /// # Errors
    /// `Unsupported` for `max == 0`; `Io`, `StorageCorrupted`, `SnapshotTooOld`.
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk>;
}

/// Snapshot reads of one table (README invariants 1 and 5). Every method reads at a `ts` in
/// `[lower(), visible_ts]`; the engine guarantees the upper bound by construction (reads
/// happen at a loaded `visible_ts` or at a pin below it). The commit section never calls these
/// methods (`assert_outside_commit_section`, unchanged).
pub trait TableReader: Send + Sync {
    /// The coverage lower bound: never above the version horizon (ADR 0017); rises in
    /// `Gc::prune` and `DurableComponent::end_replay`.
    fn lower(&self) -> Timestamp;

    /// The row `id` visible at `ts`, whole.
    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>>;

    /// The visible rows among `ids`, which must be strictly ascending (`debug_assert`); ids
    /// with no visible row are omitted. At most `WORK_BOUND` ids per lock hold (implementations
    /// that lock chunk internally). LSM: one root for the whole call, sorted batched point
    /// reads (see "LSM read path").
    fn multi_get(&self, ts: Timestamp, ids: &[RowId], projection: Projection<'_>) -> Result<Fetched>;

    /// The row holding `key` visible at `ts`.
    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Result<Option<(RowId, Row)>>;

    /// The owner of `key` visible at `ts` (uniqueness), without the row.
    fn key_owner(&self, ts: Timestamp, key: &Value) -> Result<Option<RowId>>;

    /// A chunked scan of `range` in `RowId` order: rows passing `filter` (NULL never matches;
    /// the filter column is read even if not projected). Column-format LSM runs use the
    /// columnar merge (`colscan`) for `Projection::Columns`.
    ///
    /// # Errors
    /// `UnknownColumnName`, `TypeMismatch` (filter against its column) at once.
    fn scan<'a>(
        &'a self,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: Option<&'a ValueRange>,
    ) -> Result<Box<dyn ChunkedRead + 'a>>;

    /// A chunked read of the rows whose primary key is in a non-empty `range`, in key order
    /// (`Fetched` is then in key order, not `RowId` order).
    fn key_range<'a>(
        &'a self,
        ts: Timestamp,
        range: &'a KeyRange,
        projection: Projection<'a>,
    ) -> Result<Box<dyn ChunkedRead + 'a>>;
}

/// The write side of one table. `apply` runs only in the publish step (commit section) and in
/// recovery's replay, in ascending `commit_ts`, and only for commits that mutate the table.
pub trait ApplySink: Send + Sync {
    /// Allocates the next `RowId.sequence`; never reused (invariant 4).
    fn allocate_sequence(&self) -> u64;
    /// Whether updates and deletes are applied (else `Unsupported` at operation time).
    fn supports_updates(&self) -> bool;
    /// `prepare`'s admission (outside the section): `StorageCorrupted`, `Io`. Default `Ok`.
    fn admit_write(&self) -> Result<()> { Ok(()) }
    /// Applies the table's mutations of the commit at `commit_ts`. `mutations` is non-empty
    /// (`debug_assert`). `commit_ts > applied_through()` (`debug_assert`; no density).
    /// Infallible; an unwind poisons the engine.
    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]);
    /// The last commit applied (0 before any; after `end_replay`, the replay's `visible_ts`).
    /// Not a read bound.
    fn applied_through(&self) -> Timestamp;
    /// Phase 16: `def` holds from `ts` on (DDL publish, drained section; replay). Infallible,
    /// O(slots). An LSM shape change freezes a non-empty active memtable **at `ts`**.
    fn schema_changed(&self, def: &TableDef, ts: Timestamp) { let _ = (def, ts); }
}

/// The table's manifest component (ADR 0018). Unchanged contracts, moved from `Authority`.
pub trait DurableComponent: Send + Sync {
    fn component(&self) -> Option<TableComponent>;
    fn needs_write(&self) -> bool;
    /// Drained commit section, O(1) or O(memtable freeze), no I/O. `ts = visible_ts`;
    /// `applied_through() <= ts` (no longer `==`).
    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket;
    fn write_checkpoint(
        &self,
        ticket: &CheckpointTicket,
        pin_ts: Timestamp,
        files: &mut ComponentFiles<'_>,
    ) -> Result<ComponentEdit>;
    fn installed(&self, entry: &TableComponent);
    fn checkpoint_installed(&self, c: Timestamp) { let _ = c; }
    /// Recovery: replay ended at `visible_ts`; `lower` becomes `visible_ts` and
    /// `applied_through` becomes `visible_ts`.
    fn end_replay(&self, visible_ts: Timestamp);
}

/// Version GC of one table (ADR 0006, 0017). Unchanged contracts.
pub trait Gc: Send + Sync {
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep;
    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64;
    fn live_bytes(&self) -> u64;
    fn retained_values(
        &self,
        horizon: Timestamp,
        column: ColumnId,
        default: &Value,
        rows: &[RowId],
        max: usize,
    ) -> Result<RetainedBatch>;
}

/// The background storage of an LSM table (replaces the typed `lsm_tables` handles). The
/// methods are today's `LsmAuthority` inherent methods of the same names and signatures,
/// except `freeze`, which takes its timestamp.
pub(crate) trait TableStorage: Send + Sync {
    fn table(&self) -> TableId;
    fn config(&self) -> &LsmConfig;
    fn start_storage(&self);
    fn storage_started(&self) -> bool;
    fn storage_view(&self) -> StorageView;
    fn corruption(&self) -> Option<Error>;
    fn task_dead(&self) -> bool;
    fn mark_task_dead(&self);
    /// Freezes a non-empty active memtable at `at` (the caller's drained `visible_ts`).
    fn freeze(&self, at: Timestamp) -> bool;
    fn flush_step(&self, manifest: &Mutex<Checkpointer>, task: bool) -> Result<FlushStep>;
    fn flush_oldest(&self, manifest: &Mutex<Checkpointer>) -> Result<bool>;
    fn flush_retry_at(&self) -> Option<MonoTime>;
    fn compact_step(&self, tree: Tree, manifest: &Mutex<Checkpointer>, task: bool) -> Result<CompactStep>;
    fn compaction_retry_at(&self, tree: Tree) -> Option<MonoTime>;
    fn compact_all(&self, manifest: &Mutex<Checkpointer>) -> Result<()>;
    fn memtable_merge(&self) -> Option<MemMerge>;
    fn install_memtable_merge(&self, merged: MemMerge) -> bool;
    fn spill(&self, manifest: &Mutex<Checkpointer>, allowed: &dyn Fn() -> bool) -> Result<()>;
}

/// Test and measurement probes. `#[doc(hidden)] pub` in every build (integration tests and
/// the bench use it; P2 decision log row 9). Engine code calls it only on `// probe:` lines.
#[doc(hidden)]
pub trait TableProbe: Send + Sync {
    fn version_count(&self) -> usize;
    fn key_count(&self) -> usize;
    /// Unpinned: only for a table no commit or GC changes meanwhile.
    fn latest(&self) -> Result<Vec<(RowId, Timestamp, Row)>>;
    fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> { let _ = (id, ts); None }
    fn key_changed_after(&self, key: &Value, ts: Timestamp) -> Option<bool> { let _ = (key, ts); None }
    /// LSM tables only.
    fn lsm(&self) -> Option<&dyn LsmProbe> { None }
}

/// The LSM test and measurement hooks (today's `lsm_control` targets).
#[doc(hidden)]
pub trait LsmProbe: Send + Sync {
    fn flush_oldest(&self, manifest: &Mutex<Checkpointer>) -> Result<bool>;
    fn compact(&self, tree: Tree, manifest: &Mutex<Checkpointer>) -> Result<bool>;
    fn compact_level0(&self, tree: Tree, manifest: &Mutex<Checkpointer>) -> Result<bool>;
    fn status(&self) -> LsmStatus;
    fn run_ids(&self) -> BTreeSet<FileId>;
    fn set_install_hook(&self, hook: Option<InstallHook>);
    fn set_flush_hook(&self, hook: Option<InstallHook>);
}
```

`LsmProbe` is `pub` (`#[doc(hidden)]`) because `TableProbe::lsm` returns it. Its methods use
crate types, so in practice it is called only through the `Engine::lsm_*` wrappers. Deviation
allowed: if the `Mutex<Checkpointer>` and `InstallHook` types make a `pub` trait leak private
types, `LsmProbe` becomes `pub(crate)` and `TableProbe::lsm` moves to a `pub(crate)` inherent
helper on `Table`. Record it in the implementation notes.

**The engine's table value** (replaces `Arc<dyn Authority>` in `Store::tables`, `TableAuthority`
and `lsm_tables`):

```rust
pub(crate) struct Table {
    pub id: TableId,
    pub reader: Arc<dyn TableReader>,
    pub sink: Arc<dyn ApplySink>,
    pub durable: Arc<dyn DurableComponent>,
    pub gc: Arc<dyn Gc>,
    pub storage: Option<Arc<dyn TableStorage>>,
    pub probe: Arc<dyn TableProbe>,
    /// Phase 14's last-mutation timestamp (from `Store::last_mutation`): stored (Relaxed) by
    /// the publish step for each touched table and by the engine start after recovery
    /// (`fetch_max`); read by the checkpoint capture in a drained section.
    pub last_mutation: AtomicU64,
}

impl Table {
    /// All trait objects from one implementation.
    pub fn new<T>(id: TableId, a: Arc<T>, storage: Option<Arc<dyn TableStorage>>) -> Self
    where T: TableReader + ApplySink + DurableComponent + Gc + TableProbe + 'static;
    /// The read-fault test wrapper replaces `reader` and `sink` only.
    pub fn with_faults(self, faults: Arc<ReadFaults>) -> Self;
}
```

### Catalog snapshot

```rust
/// Immutable; replaced as a whole by DDL (P2 decision log row 8).
pub(crate) struct CatalogSnapshot {
    pub catalog: Catalog,                          // today's struct, unchanged
    pub tables: BTreeMap<TableId, Arc<Table>>,
}

// EngineInner: `store: RwLock<Store>` is replaced by
catalog: RootCell<CatalogSnapshot>,               // LockClass::Catalog (new), rank ROOT, O(1)
// CommitSection gains
catalog: Arc<CatalogSnapshot>,                    // the section's copy, equal to the cell's
```

- **Writers.** Only DDL (`ddl.rs`, in a drained section) and engine construction (`open.rs`).
  DDL builds the next snapshot by cloning the catalog vectors (O(catalog entries), DDL only)
  and sharing every existing `Arc<Table>`. Then it runs today's steps in this order:
  1. `section.catalog = next.clone()`, then `catalog.swap(next)`; the old `Arc` is dropped
     after the section is released;
  2. `schema_changed` (`ALTER TABLE`), the commit-stream push and the history push;
  3. `visible_ts.store(ts, Release)`.

  This replaces `apply_ddl_and_publish`, and `Store::apply_ddl` is deleted: DDL applies no
  table.
- **Readers.**
  - `Txn::begin` loads `visible_ts` (Acquire), then the snapshot. The swap happens before the
    publish of `visible_ts` (mutex release, then the Release store), so a reader that saw
    `visible_ts ≥ T` loads a snapshot with every DDL at or below `T`.
  - The `Txn` keeps the `Arc` for its life: `resolve`, `authority_of`, `conformer`,
    `table_def` and `projections_of` read it without any lock.
  - Engine-level accessors (`Engine::coverage`, stats, maintenance) load the cell once per
    call.
  - A newer snapshot is harmless for an old reader. Entries carry `commit_ts` and the catalog
    version, and lookups go by version, as today.
- **Publish step.** It reads `section.catalog` (no lock). `Pending` carries the touched
  tables' `Arc<Table>` (below), so the publish does no map lookup at all.
- `Store`, `apply_and_publish`, `apply_ddl_and_publish` and `Store::apply_commit` are deleted.
  `Store::last_mutation` moves to `Table::last_mutation`. `rank::STORE` and `LockClass::Store`
  are removed, and so is the `assert_not_held` entry in `lock_manifest`. The ADR 0019 lock-class
  list is updated in the work-bound test.

### Every `lsm_tables` bypass and its replacement

| Site (today) | What it does | Replacement |
| --- | --- | --- |
| `lib.rs` `EngineInner::lsm_tables`, `TableAuthority` | the typed registry | deleted; `Table::storage` |
| `open.rs` `from_parts` (split of `TableAuthority`, `start_storage` loop) | fills the registry, starts storage | builds `Table`s into the first `CatalogSnapshot`; `for t in tables { t.storage.start_storage() }` |
| `open.rs` `new_authority`, `open_authority` | return `TableAuthority { authority, lsm }` | return `Table` (`Table::new(id, lsm.clone(), Some(lsm))`; faults through `Table::with_faults`) |
| `ddl.rs` `create_table` (inserts into `lsm_tables`) | registers a new LSM table | the new `Table` enters the next snapshot; `start_storage` before the swap |
| `lib.rs` `Engine::from_inner` (spawns one storage task per `lsm_list()`) | storage tasks | iterates the snapshot's tables with `storage` |
| `maintenance.rs` `maintain` (`lsm_list`), `spawn_storage_task` (`lsm_of`) | storage steps without executor; task body | `self.storage_tables()` (snapshot filter) and `table.storage` |
| `storage.rs` `lsm_list`, `lsm_of`, `lsm_tables_empty` | lookups | `storage_tables() -> Vec<Arc<dyn TableStorage>>`, `storage_of(t) -> Option<Arc<dyn TableStorage>>`, `has_storage_tables()`, all from one snapshot load |
| `storage.rs` `storage_step`, `freeze_step`, `stall_of`, help, `storage_task_dead`, `maintain_storage*` | scheduler, stall rule, help | unchanged logic over `&dyn TableStorage`; `freeze_step` passes the drained `visible_ts` |
| `storage.rs` `admit_lsm_write(t)` (called by `Txn::prepare` beside `admit_write`) | write stall | `admit_storage(&Table)`: `prepare` resolves the `Table` once and calls `sink.admit_write()` then `admit_storage` |
| `checkpoint_capture.rs` `checkpoint_flushing` | freezes every LSM table | `storage_tables()`, `freeze(visible_ts)` per drained maintenance section |
| `lsm_control.rs` `lsm_table` and every `lsm_*` hook | test and measurement hooks | `storage_of(t)` for `lsm_compact_all`, `lsm_freeze`; `table.probe.lsm()` (`// probe:`) for flush, compact, level-0 drain, status, run ids, hooks |
| `recovery.rs` replay (`t.lsm` → `spill`), `EngineReplay` tables, `spilling` | replay spills | `Table::storage` |

### Publish-step invariants

Commit apply runs inside `publish_one`, in the flat-combining publish step (ADR 0023 decision
2.4). Phase 21 changes only *which* tables are applied. These must hold, and each is tested:

- **P1 Order.** Commits publish in `commit_ts` order (`debug_assert` `commit_ts == visible + 1`,
  unchanged). Within a publish: table applies, then the synchronous representations, then the
  commit stream, then `visible_ts.store(Release)`.
- **P2 Atomic visibility.** A reader at `ts ≤ visible_ts` sees every table's part of every commit
  at or below `ts`, and none above. The only visibility point is `visible_ts`. Untouched tables
  have no versions in between. (Loom: the two-table commit model, plus a third untouched table
  read concurrently.)
- **P3 Per-table order.** A table's applies have strictly ascending `commit_ts`
  (`debug_assert` in every implementation). This also holds in replay.
- **P4 Infallible, poison on unwind.** `PoisonOnUnwind` wraps the table applies, as today. A
  synchronous representation's unwind disconnects only that representation (ADR 0016).
- **P5 No reads in the section.** `assert_outside_commit_section` is unchanged. The only
  storage calls in the section are `apply`, `schema_changed`, `begin_checkpoint`, `freeze` and
  the probes on `// probe:` lines.
- **P6 Drained holders.** In a drained section, `visible_ts == assigned_ts` and every published
  commit is applied. The checkpoint capture calls `begin_checkpoint(visible_ts, ..)` for every
  table, and dirtiness comes from `Table::last_mutation` and the table's own state. A clean
  table's entry is raised to `C` (`RaiseReplayFrom`), so a table that is rarely written does
  not hold back WAL truncation.
- **P7 Explicit points in time.** `freeze(at)`, `begin_checkpoint(ts)` and
  `schema_changed(def, ts)` use the caller's timestamp, never `applied_through`. Impl note 7 of
  Phase 20 is unchanged: a memtable an apply freezes at an `Async` commit's timestamp is made
  durable before its flush.

**Apply algorithm** (`publish_one`, replacing `Store::apply_commit`):

1. `prepare` resolves the write set's tables from the `Txn`'s snapshot, once each, in
   `TableId` order. It calls `admit_write` and `admit_storage`, and passes the
   `Vec<Arc<Table>>` on. `Pending` gains `tables: Vec<Arc<Table>>`, the touched tables in
   `TableId` order. DDL records have none.
2. The record's mutations are in write-set order, sorted by `(TableId, RowId)`
   (`debug_assert`). The publish walks `record.mutations.chunk_by(|a, b| a.table == b.table)`
   zipped with `pending.tables` and with the `prevs` slices.
   - It builds the `Applied` slice per run in one reused `Vec`.
   - It calls `table.sink.apply(commit_ts, run)`.
   - It stores `table.last_mutation = commit_ts`.

   A run whose table differs from the next table handle is an engine bug (`assert!`, an
   unwind, so it poisons).
3. Then come the representations, the stream and `visible_ts`, as today.

**Recovery** (`recovery.rs`) already applies records only to the tables they touch
(`by_table`). It switches to `Table` and `chunk_by`. `live()` and `key_taken()` read at
`sink.applied_through()`, which keeps today's meaning: "every replayed record below `ts`
touching the table is applied".

### LSM read path

`crates/nexdb-lsm` (`run.rs`, `iter.rs`) and `crates/nexdb-txn/src/lsm.rs`:

1. **Lazy decoding of entries-format blocks** (`Block::decode`):
   - **At decode time:** check the CRC, the framing, the entry count, the order and the
     row-key length, as today. Then walk each put value's row encoding **without allocating**:
     type tags and lengths only, no UTF-8 check, no JSON parse. The walk checks that the value
     frames exactly and computes the block's charge exactly. The charge is today's formula
     plus the raw bytes, kept as a `Box<[u8]>` (`Vec::into_boxed_slice`, no copy).
   - **Values** become `Values::LazyEntries { raw, value_ranges, cells:
     Box<[OnceLock<Result<Option<RunValue>, String>>]> }`. A value is decoded on first access
     with today's full validation (UTF-8, JSON parse).
   - **`Block::value(i)` becomes `Result<Option<&RunValue>, String>`.** `RunHandle::get`,
     `RunCursor` and `EntryRef` map an error to `StorageCorrupted { file, offset of the block
     }`. Corrupt bytes under a valid CRC are a writer bug. They now surface at access instead
     of at block read, as an error, never a panic, and they never poison.
   - **Column blocks** keep their `Values::Lazy` (Phase 15 decision 9).
   - **Projected decode:** `Block::value_columns(i, slots: &[usize]) -> Result<Vec<Value>,
     String>` decodes only the requested slots. The row codec is sequential (tag, length), so
     it skips the others without allocating. It does not fill the whole-row cell. It serves
     `Projection::Columns` in `multi_get`, `scan` and `key_range`.
2. **Sorted, batched `multi_get`** (`nexdb_lsm::iter::multi_point_read`):

   ```rust
   pub fn multi_point_read(
       mems: &[Mem<'_>],
       levels: &Levels,
       keys: &[&[u8]],                 // strictly ascending
       at: Timestamp,
       out: &mut Vec<Option<(Timestamp, Option<RunValue>)>>,   // one per key
   ) -> Result<()>;
   ```

   - It loads one root for the call.
   - It makes one pass over the sources, newest first. Each source is visited only for the
     keys not yet resolved. A key is resolved by the newest source holding a version at or
     below `at`.
   - Per run, the keys are filtered through the key range and the Bloom filter. The index is
     searched forward from the previous key's block (galloping), and **the current block is
     reused while the next key falls in it**, so a run touches each needed block once.
   - Memtables use their ordered cursors.
   - `LsmAuthority::multi_get` encodes the row keys of `ids` (ascending sequence → ascending
     keys), calls it and builds `Fetched`.
3. **`key_range` without per-key row-tree lookups.** Each chunk does this:
   1. load one root for both trees (review 13b-6);
   2. walk at most `max` keys of the key tree, collecting `(key, owner seq)`;
   3. sort and dedupe the sequences;
   4. one `multi_point_read` on the row tree;
   5. emit in key order. A key whose owner has no row at `ts` is today's `missing_row`
      (`SnapshotTooOld` or `StorageCorrupted`).
4. **Reads into caller buffers.** `VfsReadFile` gains

   ```rust
   /// Reads up to `buf.len()` bytes at `offset` into `buf`; returns the bytes read (short at
   /// the end of the content, 0 past it). Default: `read_at` and a copy.
   fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<usize>;
   ```

   - `StdVfs` implements it with `FileExt::read_at` (one `pread`, no intermediate `Vec`).
   - `SimVfs` copies from its file state.
   - `CheckedVfs` forwards it, keeping its section-I/O check.
   - `RunHandle::read_block` and `read_raw` allocate the block buffer once, at its index
     length, and read into it.

### Streaming

```rust
// nexdb-txn
pub struct BatchStream<'t> { /* txn: &'t Txn, cursor: Box<dyn ChunkedRead + 't>, overlay */ }
impl Iterator for BatchStream<'_> { type Item = Result<Batch>; }

impl Txn<'_> {
    /// The table's visible rows at the snapshot as batches of `columns`, `RowId` order, with
    /// the write-set overlay; each batch has at most `EngineConfig::stream_batch_rows` rows
    /// (default 8 192) and at least one unless it is the last. Each `next()` runs under the
    /// read guard (`SnapshotTooOld` once the pin is excluded); no lock is held between calls.
    pub fn table_columns<'t>(&'t self, t: TableId, columns: &[ColumnId], filter: Option<&ValueRange>)
        -> Result<BatchStream<'t>>;
    /// The same over whole rows (all columns of the snapshot's definition).
    pub fn rows<'t>(&'t self, t: TableId) -> Result<BatchStream<'t>>;
    /// Unchanged signature: `table_columns` collected into one `Batch`.
    pub fn scan_table_columns(&self, t: TableId, columns: &[ColumnId], filter: Option<&ValueRange>)
        -> Result<Batch>;
}

// nexdb-query `Reader` gains (with these defaults for other readers):
fn table_columns<'r>(&'r self, t: TableId, columns: &[ColumnId], filter: Option<&ValueRange>)
    -> Result<Box<dyn Iterator<Item = Result<Batch>> + 'r>>;   // default: once(scan_table_columns)
fn rows<'r>(&'r self, t: TableId) -> Result<Box<dyn Iterator<Item = Result<Batch>> + 'r>>;
                                                              // default: once(rows_to_batch(scan))
```

- **Overlay.** The stream pulls `next_chunk(work_batch)` until it holds ≥ `stream_batch_rows`
  rows or `more` is false. After each chunk it merges the write set's own rows of the table
  with `RowId ≤ examined_through` (or all remaining own rows at the end), with today's
  `overlay` semantics:
  - a committed row whose `RowId` is in the write set is dropped;
  - own inserts and updates that pass the filter are added, in `RowId` order.

  `colscan::LsmColumnScan` reports `examined_through` (the last sequence it merged).
- **Executor** (`exec.rs`): `scan()` returns `Input::One(Batch)` or `Input::Stream(..)`, the
  stream for `Scan::TableColumns` and `Scan::RowFull`.
  - **Aggregates:** an `Aggregator` keeps a `BTreeMap<Vec<Value>, usize>` from group key to
    group index, with per group `Sums`, `count`, and a running `min`/`max` `Value`. It folds
    each batch's selected rows (residual applied per batch), then emits as today: groups in
    key order, `ORDER BY`, `LIMIT`. The results equal today's one-batch `aggregate` exactly,
    including NULL rules and overflow errors. `MIN`/`MAX` no longer need member lists.
  - **Non-aggregates:** the selected rows of each batch are appended to the output columns.
    Without `ORDER BY`, a `LIMIT n` stops pulling once `n` rows are selected. With `ORDER BY`,
    everything is collected, then sorted, as today.
  - **`Trace`** gains `batches: usize`.
- **Lock-hold and pins.** A stream keeps the `Txn`'s pin (the `Txn` is borrowed). The LSM
  cursor holds one `Arc<LsmRoot>` per chunk; it reloads the root per chunk, as `scan_key_range`
  does today, so a long stream does not retain old runs. Nothing is held between `next()`
  calls.

Reference design: DuckDB's `DataTable::InitializeScan`/`Scan` (a chunked scan with column ids,
filters and the transaction-local storage merged in) and `DataTable::Fetch` (row identifiers →
a columnar chunk of some columns), in `refs/duckdb/src/storage/data_table.cpp` and
`local_storage.cpp`. Studied, not copied. RocksDB's `MultiGet` and LevelDB's block format are
not cloned in `refs/`; the batched point read above is our own design.

### Engine callers switched to the new reads

| Caller | Today | Phase 21 |
| --- | --- | --- |
| `Txn::index_lookup_unguarded`, `index_scan` (index.rs ~2017–2050) | `get` per candidate | `multi_get(ids, Rows)` / `multi_get(ids, Columns)`; a missing id is `missing_index_row` |
| `committed_matches` dirty recheck, `facet_counts_unguarded` recheck | `get` per dirty seq | `multi_get` of the dirty candidates (bitmap order is ascending), `Columns{[indexed column]}` |
| `Txn::scan_range_unguarded` | `scan_key_range` → `Vec` | `key_range` cursor collected |
| `Txn::scan_unguarded`, `scan_committed`, `read_all` users (checkpoint full-state writer, index and projection builds, `latest_versions`) | `scan_chunk` loop | `scan(RowIdRange::all(), Rows, None)` cursor; `TableFileWriter::push_all` is fed by the cursor |
| `Txn::scan_chunk` (public) | `scan_chunk` | `scan(RowIdRange::after(after), Rows, None).next_chunk(max)`, mapped to `RowChunk` (`resume_after = examined_through` if `more`) |
| `Txn::scan_table_columns_unguarded` | `column_scan` | `table_columns` stream collected |

### Concurrency

- **New lock class `Catalog`** (the catalog root cell, rank `ROOT`, O(1), no work). It replaces
  `Store`. No storage lock is taken under it.
- **The publish step takes no catalog lock**: it uses the section's copy and `Pending.tables`.
- **`multi_get` on the reference and columnar authorities** walks at most `work_batch` ids per
  read-lock hold and releases the lock between holds. Each hold is consistent by the existing
  chunked-read argument: the pin, apply never changes versions at or below `ts`, and GC keeps
  them.
- **LSM reads** take no table lock (root load). `OnceLock` cells make concurrent lazy decodes
  of one cached block race-free. Two threads may both decode a value; one result is kept.
- **Lazy decode in the commit section:** none, since the section never reads (P5).

### Measurement

- **Gateway suite `reads`** (new in `scripts/bench/gce-startup.sh`):
  - `lsm-reads --rows 1000000 --ops 20000` (`SimVfs`);
  - `latency --seconds 60 --storage lsm` (`SimVfs`);
  - `eshop --dir /mnt/nvme/eshop` (NVMe);
  - `eshop-analytics --dir /mnt/nvme/analytics` (NVMe, 10 M lines).

  The split between `SimVfs` and the real disk follows decision log row 4.
- **Runs:**
  - `p21-pre-1` at the script-only commit that adds the suite, before work item 1;
  - `p21-post-1..3` at the commit of item 9.

  About $1.5 in total, within the decision log's limits.
- **`lsm-reads` gains two operations:** "100 gets by RowId" (100 sorted random present
  `RowId`s, one `get` each) and "multi_get of 100 RowIds" (the same ids, one `Txn::get_many`).
  The pre-phase binary does not have them. Their criterion compares them within one post run.
- **New public reads used by the bench:**
  - `Txn::get_many(t, &[RowId]) -> Result<Vec<(RowId, Row)>>`: sorted and deduplicated
    internally, with the overlay;
  - `Txn::get_many_columns(t, &[RowId], &[ColumnId]) -> Result<Batch>`.
- A developer-VM run before and after is a sanity check only, not the criterion.
- **Results** go in `docs/experiments/phase-21-results.md`, with the Phase 18 medians alongside.

## Test plan

- **Unit, per implementation** (`reference.rs`, `columnar.rs`, `lsm/tests.rs`):
  - `multi_get` against `get` per id: random sorted subsets with absent, deleted and updated
    ids, at random covered `ts`, both projections;
  - `scan` with ranges, projections and filters against today's `scan_chunk` plus client
    filtering;
  - `key_range` against the reference.

  The existing `assert_reads_equal` and `assert_column_scans_equal` LSM-vs-reference harness
  is extended (exit 5 correctness).
- **Lazy decode** (`nexdb-lsm`):
  - **Property test:** arbitrary bytes and arbitrary valid blocks with flipped bytes and the
    CRC recomputed. `Block::decode` plus every `value` / `value_columns` access never panics
    and returns `Ok` or `Err`.
  - **Projected and whole decodes agree** on valid blocks.
  - **Corrupt value under a valid CRC:** an engine `get` and `multi_get` return
    `StorageCorrupted` naming the run file and block offset, and the engine is not poisoned.
    This is a new case in `tests/read_errors.rs`.
- **Batched point read:** `multi_point_read` equals a `point_read` per key over random trees
  (memtables, frozen memtables, L0 overlap, deeper levels, tombstones, versions above `at`).
  Its block-touch counter equals the number of distinct blocks holding the keys (exit 5 blocks
  criterion, deterministic).
- **Touched-only apply** (exit 3):
  - A probe counts `apply` calls per table. With 1 and with 200 tables, a commit touching
    tables {3, 7} calls exactly those two. DDL calls none. `ALTER TABLE` calls
    `schema_changed` once.
  - **Cold table WAL truncation:** table A is written once; then 10 checkpoints run while only
    table B is written. After them the WAL segments below A's write are deleted and A's
    `replay_from` equals the last checkpoint's `C`. LSM and reference.
  - **Freeze points:** `checkpoint_flushing` on a cold LSM table freezes at the drained
    `visible_ts`, not at its `applied_through`.
- **Model differential** (`tests/differential.rs`):
  - the `EngineTarget` gains operations `get_many`, `get_many_columns`, `table_columns`
    (stream, random `stream_batch_rows` 1–64), `rows` and `scan_range`, compared with the
    model at the same snapshot;
  - histories over 2–8 tables where most commits touch one table;
  - all three storages, plus `NEXDB_LSM_TINY` (exit 8).
- **Crash loop:** the driver's workload gains multi-table transactions and a cold table. CI
  seeds as today; a `release-checked` campaign of 200 seeds per storage, sync and 50 % async
  (exit 8). The touched-only apply and the explicit freeze points change `replay_from`
  arithmetic, which this covers.
- **Loom** (`store.rs` models move to `table.rs` / `catalog.rs`):
  - `loom_reader_never_sees_unpublished_versions`, `loom_two_table_commit_is_atomic_for_readers`
    (plus a third, untouched table read concurrently: P2);
  - `loom_ddl_is_atomic_for_readers` on the `RootCell` snapshot swap (exit 4);
  - `loom_chunked_scan_is_a_snapshot` on the `ChunkedRead` cursor.
- **Work bound** (`tests/work_bound.rs`):
  - reference `multi_get` of 5 000 ids, `key_range` and `scan` cursors: at most `work_batch`
    items per hold;
  - the `Catalog` class reports no work;
  - the class list loses `Store`.
- **Streaming** (`nexdb-query`):
  - **Property test:** random tables and queries (`GROUP BY`, all aggregates, NULLs,
    residuals, `ORDER BY`, `LIMIT`), streamed with `stream_batch_rows` ∈ {1, 7, default},
    give results equal to the collected one-batch path (exit 6).
  - **Counting `Reader`:** an aggregate over 100 000 rows never holds more than one batch, and
    `LIMIT 10` without `ORDER BY` pulls at most one batch beyond the tenth row.
  - **Read fault at batch k:** the error is returned, nothing is poisoned, and the `Txn` stays
    usable.
  - **Pin excluded mid-stream:** the next `next()` returns `SnapshotTooOld`.
- **check-disallowed:** a `TableProbe` call (`.probe.`, `.probe()`) in `crates/nexdb-txn/src`
  non-test code without a `// probe: <why>` marker on the line or the line before fails the
  script. Its fixture proves that the check fires (exit 2).
- **Measurement:** the gateway suite `reads` (exits 5 and 7).

## Decisions

Taken by agent judgment under the P2 delegation; each with its reason. To be added to the P2
decision log when the spec is approved.

1. **A fifth trait, `TableStorage`, for background LSM work**, rather than putting flushes and
   compactions on `DurableComponent`. They are storage scheduling, not the manifest-component
   protocol, and only LSM tables have them. With `Option<Arc<dyn TableStorage>>` the engine
   asks "does this table have background storage" without naming the type.
2. **`TableProbe` is compiled in every build, `#[doc(hidden)] pub`, with a marker check**, not
   `#[cfg(any(test, feature = "testing"))]`. The integration tests and the bench use
   `version_count` and the LSM hooks, and decision log row 9 rejected a feature flag for the
   same reason. The marker check gives the "test-only" guarantee for engine code.
3. **The coverage upper bound becomes `visible_ts`** instead of a per-table watermark raised
   for every table. That is the only way the apply is O(touched) (ADR 0024 decision 3). The
   per-table read upper-bound `debug_assert`s are dropped: reads happen at a loaded
   `visible_ts` or below by construction, and `Txn::guarded`'s lower-bound check stays.
4. **Projection returns a `Batch`, not sparse `Row`s.** Rows with unrequested slots set to NULL
   would be misread as data by any `Row::slot` caller. The column shape is what the projected
   callers (index scans, facets, streams) consume anyway.
5. **Lazy decoding validates framing eagerly and values on access**, the same split as column
   blocks (Phase 15 decision 9). The CRC already covers bit rot. Eager full validation is what
   costs (a JSON parse per entry), so this moves only writer-bug detection to the access
   path. The cache charge stays an exact upper bound, fixed at insert.
6. **`Txn::scan_chunk` stays** (bench, tests) as a wrapper over the cursor; no caller changes.
7. **`Pending` carries the touched `Arc<Table>`s**, resolved in `prepare`, outside the
   section. Tables are never dropped, so the handles stay valid, and the publish does no
   lookup.
8. **Measurement on the gateway, pre and post**, rather than against Phase 18's numbers. Phases
   19 and 20 changed the engine since; Phase 18 medians are reported for context only.
9. **Streaming stops at the `Reader`/executor boundary.** `ResultSet` stays materialized, and
   aggregates' results are small. Streaming results to callers belongs with the P3 operator
   tree.

## Open questions

None blocking. For the reviewers:

1. Exit 5's cold point-read target (≤ 0.8 ×) is an estimate. It assumes eager decode of about
   30–40 entries per 4 KiB block is a large share of the 31 µs. If the pre-phase run shows the
   block read itself dominates on `SimVfs`, the criterion is revisited before implementation,
   not after.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-21/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Trait split: `table.rs` traits, `Table`, implementations for reference, LSM, columnar (method moves), `FaultyAuthority` on `TableReader` + `ApplySink`, `FullStateDurability` rename, `TableProbe` with marker check. Reads keep today's shapes behind the new names (`scan` cursor wraps `scan_chunk`); apply still reaches every table through `ApplySink` | `Authority` deleted; full DoD; `cargo nextest list` unchanged except renamed unit tests (listed in notes); check-disallowed fixture | Phase 20 | Pending | |
| 2 | `lsm_tables` removal: `TableStorage`, `LsmProbe`; every [bypass site](#every-lsm_tables-bypass-and-its-replacement) switched | Exit 2 (`rg` checks); full DoD incl. `NEXDB_LSM_TINY`; storage tasks, stalls and help tests unchanged | 1 | Pending | |
| 3 | Catalog snapshot: `CatalogSnapshot` in a `RootCell`, the section's copy, `Txn` holds its snapshot, `Table::last_mutation`, `Store` and `LockClass::Store` deleted | Exit 4; loom DDL model; work-bound class list | 2 | Pending | |
| 4 | Touched-only apply: `Pending.tables`, `chunk_by` apply, no DDL apply, coverage `[lower, visible_ts]`, `freeze(at)`, `schema_changed` at `ts`, `begin_checkpoint` `<=`; recovery on `Table` | Exit 3; P1–P7 tests (apply count, cold-table WAL, freeze points, loom P2); crash-loop campaign 200 seeds × storage × sync/async | 3 | Pending | |
| 5 | `TableReader` reads: `multi_get`, `scan` (range, projection, filter), `key_range` cursors on reference and columnar (chunked holds); engine callers switched (index lookups and scans, facet rechecks, scans, `Txn::scan_chunk`); `Txn::get_many`, `get_many_columns` | Unit and differential read tests; work bound for `multi_get` and cursors; `column_scan` and `scan_chunk` gone | 4 | Pending | |
| 6 | LSM lazy entries decode, `value_columns`, `Result` value access, `read_into` (`StdVfs`, `SimVfs`, `CheckedVfs`), block buffers | Lazy-decode property test; corrupt-value read error; projected = whole decode; `read_into` unit tests per `Vfs` | 5 | Pending | |
| 7 | LSM `multi_point_read`, `LsmAuthority::multi_get`, `key_range` through batched row reads, LSM `scan` projection | Batched-read equality and block-count tests; LSM-vs-reference harness | 6 | Pending | |
| 8 | Streaming: `BatchStream`, `Txn::table_columns`, `Txn::rows`, `stream_batch_rows`, `colscan` `examined_through`, `Reader` methods, streaming executor (aggregator, LIMIT stop), `Trace::batches` | Exit 6 tests; existing query tests unchanged | 5 | Pending | |
| 9 | Measurement: `lsm-reads` new operations, gateway suite `reads`, runs `p21-pre-1`, `p21-post-1..3`, `phase-21-results.md` | Exits 5 and 7 met, or the miss recorded and taken back to design | 7, 8 | Pending | |

Item 9 starts first with a script-only commit (`Work-Item: phase-21/9`) that adds the suite
`reads` to `gce-startup.sh`; `p21-pre-1` runs at that commit, before item 1 lands. The
`lsm-reads` operations added later are compared within the post runs only.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
