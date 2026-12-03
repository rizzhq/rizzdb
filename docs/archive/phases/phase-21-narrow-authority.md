# Phase 21 — Narrow `Authority`; streaming and batched reads

- **Status:** Done (2026-11-16; results in
  [phase-21-results.md](../experiments/phase-21-results.md), three gate misses recorded in
  note 35 and decision log row 14). Approved (2026-11-15, by agent judgment after one agent review round, 10
  findings, all resolved in the Review log; [P2 decision log](../p2-decision-log.md) row 11)
- **Plan section:** [`docs/p2-plan.md#phase-21--narrow-authority-streaming-and-batched-reads`](../p2-plan.md)
- **ADRs:** [0024](../../adr/0024-narrow-table-storage-traits.md) (new, Accepted; supersedes two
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
   (ADR-0024), plus the optional `TableStorage` and the test-only `TableProbe`, have the
   signatures below. The reference, LSM and columnar authorities implement them;
   `FaultyAuthority` implements `TableReader`, `ApplySink`, `Gc` and `DurableComponent` (not
   `TableStorage` or `TableProbe`). Every one of today's 29 trait methods has the destination
   in the [method table](#where-every-authority-method-goes).
2. **No bypass.** `EngineInner::lsm_tables`, `TableAuthority`, `lsm_list`, `lsm_of`,
   `lsm_table` and `admit_lsm_write`'s typed lookup are gone. `rg -w
   'lsm_tables|TableAuthority|lsm_of|lsm_list'` over `crates/` finds nothing, and
   `LsmAuthority` is named only in `lsm.rs`, `lsm/` and `open.rs` (`recovery.rs` loses its
   import and `RecoveredTable::lsm`; it holds `Table`s). Engine calls of
   `TableProbe` stand only on lines marked `// probe:`, checked by `check-disallowed.sh`.
3. **Touched-only apply.** A commit calls `ApplySink::apply` exactly once per table it
   mutates and never for another table; the synchronous representations (indexes,
   projections) of untouched tables are not called either (no dense `advance`). DDL calls
   none. This is tested by counting table applies and representation-writer calls with 1 and
   200 tables, some of them indexed. The publish-step invariants P1–P7 [below](#publish-step-invariants)
   hold, checked by the model differential, the crash loop and loom.
4. **Catalog snapshot.** `RwLock<Store>` and `LockClass::Store` are gone. The catalog and the
   table registry are one immutable `CatalogSnapshot`, published through a `RootCell`. A
   `Txn` loads it once at begin and takes no catalog lock afterwards. A loom model shows that a
   reader resolves a new table if and only if its snapshot is at or above the DDL.
5. **LSM read path.** Lazy decoding of entries-format blocks; a sorted, batched `multi_get`;
   `key_range` without per-key row-tree point reads; block reads into caller buffers. The
   measured criteria follow, all `lsm-reads --rows 1000000 --ops 20000` on `SimVfs` (decision
   log row 4), on the gateway host (`c3-standard-4-lssd`), post-phase median of three runs
   against the pre-phase median of three runs (see [Measurement](#measurement)). Counters are
   deterministic for a seed; latencies are medians.

   | Operation (lsm-reads, LSM) | Phase 18 baseline (median) | Criterion |
   | --- | --- | --- |
   | key range of 100, blocks per op | 91.8 | ≤ 10 |
   | key range of 100, warm p50 | 134 µs | ≤ 0.5 × pre |
   | point by RowId / by key, cold: values decoded per op (new counter) | ≈ entries per block (eager) | ≤ blocks touched per op (one entry per touched block) |
   | point by RowId / by key, cold: blocks touched per op | 1.0009 / 2.0009 | ≤ pre + 0.01 (unchanged) |
   | point by RowId / by key, cold and warm p50 | 31.0 / 36.7 µs cold, 2.2 / 5.8 µs warm | ≤ 1.05 × pre (no regression) |
   | RowId range of 10 000, warm p50 | 3.34 ms | ≤ 1.05 × pre (no regression) |
   | multi_get of 100 RowIds (new), warm p50 | — | ≤ 0.5 × "100 gets by RowId" (new) in the same run |

   - **Blocks ≤ 10 for a key range of 100** assumes the bench's load order: `lsm-reads` loads
     keys ascending through `data::load` (experiments.rs:2207), so key `k` has `RowId`
     sequence ≈ `k` and 100 consecutive keys own ≈ 100 consecutive rows. Those lie in about
     3.5 row blocks (the "RowId range of 100" row reads 3.46) plus 1–2 key-tree blocks. A
     random load order would not meet it, and that is not what the criterion claims.
   - **Values decoded per op** is a new `LsmStats` counter (`entry_values_decoded`, beside
     `column_values_decoded`); `lsm-reads` reports it per operation. The pre-phase binary
     lacks it; the criterion is checked on the post runs against the design bound, and the
     eager figure is computed from the pre runs' blocks touched × entries per block.
   - The warm no-regression rows also guard the larger cache charge of lazy blocks (see "LSM
     read path", charge).

6. **Streaming.**
   - `Txn::table_columns` and `Txn::rows` return batch streams, and the `Reader` trait has
     them.
   - `rizzdb_query::execute` consumes `Scan::TableColumns` and `Scan::RowFull` batch by batch.
     Aggregates hold one batch plus the group state; a `LIMIT` without `ORDER BY` stops
     reading once it has enough rows. No batch exceeds `stream_batch_rows` (carry-over
     buffer).
   - `scan_table_columns` remains as the stream collected into one `Batch`.
   - A counting test shows that an aggregate over 100 000 rows never holds more than one
     stream batch.
   - Streamed and collected results are equal, by a property test.
7. **No regression** (gateway host, `eshop` on NVMe, post median of three against the pre
   median of three):
   - ops/s ≥ 0.95 × pre;
   - no operation's p50 above 1.1 × pre;
   - facet and history p50 are **reported, not gated** beyond that (they read through the new
     batched, projected index paths; their gain is a measurement, not a promise);
   - `latency --storage lsm --seconds 60`: commit p50 ≤ 1.1 × pre;
   - `eshop-analytics` Q2 and Q3 warm ≤ 1.05 × pre.
8. **Correctness:**
   - the full definition of done, including loom and `RIZZDB_LSM_TINY`;
   - the model differential with the new read operations;
   - the crash loop, 200 seeds per storage in a `release-checked` campaign, with multi-table
     workloads and a cold table;
   - the work bound for the new chunked reads.

## Scope

**In:** exits 1–8, ADR-0024, the gateway suite `reads`, and the touched-only apply of the
synchronous representations (review finding 2).

**Out:**
- **Partial-column updates** (stock decrement without rewriting the product row). This is
  Phase 22 in the plan (with the WAL record change and its ADR); checkout and price_stock keep
  their full-row rewrites in this phase.
- **Composite keys and key encoding** (Phase 22). `key_range` takes today's `KeyRange` over
  one `Value`.
- **Column format v2, vectorized decode, the no-merge fast path** (Phase 25). The columnar
  merge (`colscan`) only gains the chunk position it reports.
- **Streaming `ResultSet` to the caller, and streaming index or projection scans.** Index
  results are bounded by the bitmap; projections retire in Phase 25.
- **Parallel apply** (ADR-0023 alternatives), an LSM read-ahead or prefetch, `io_uring`.
- **Facet dirtiness** (Phase 24).
- **Owned sessions** (Phase 26). Streams borrow the `Txn`.

## Design

### Where every `Authority` method goes

| Today (`Authority`) | Phase 21 | Notes |
| --- | --- | --- |
| `coverage` | `TableReader::lower` + engine `visible_ts` | Upper bound is `visible_ts` (ADR-0024 decision 3); `Engine::coverage(t)` composes them; the per-table `check_covered` upper asserts go, replaced by `debug_assert!(read_ts <= visible_ts)` in `Txn::guarded` |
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
| `latest` (default) | `TableProbe::latest` | Unpinned; tests only; reads at `ApplySink::applied_through()` (today `coverage().upper`, authority.rs:693) |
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

All in `crates/rizzdb-txn/src/table.rs` (new; `authority.rs` keeps `Applied`, `Prev`,
`CheckpointTicket`, `ComponentFiles`, `RetainedValues`, `RetainedBatch` and the full-state
helpers). They are `pub` and re-exported, as `Authority` is today, except `TableStorage` and
`LsmProbe`, which are `pub(crate)`.

```rust
/// Which columns a read returns (ADR-0024 decision 1).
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

/// A chunked read at one snapshot. Holds no engine lock between calls (ADR-0019).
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
    /// The coverage lower bound: never above the version horizon (ADR-0017); rises in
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

/// The table's manifest component (ADR-0018). Unchanged contracts, moved from `Authority`.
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

/// Version GC of one table (ADR-0006, ADR-0017). Unchanged contracts.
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
    /// The read-fault test wrapper replaces `reader`, `sink`, `gc` and `durable`: read faults
    /// fire in `retained_values` (index prunes) and in a full-state `write_checkpoint`, whose
    /// chunk reads go through the wrapped reader. `read_errors.rs`
    /// (`checkpoint_read_error_installs_nothing` and the others) passes unchanged.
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
- **Sequence step (review finding 1).** The Phase 16 `SchemaChanged` check (txn.rs
  `validate_and_assign`, "latest catalog version") and the debug cross-check read
  **`section.catalog`**, the section's current snapshot, never the `Txn`'s own snapshot: the
  check exists to see DDL committed after the transaction began. Test: `ALTER TABLE … ADD`
  after `begin`, then a put to that table → `SchemaChanged`, on every storage.
- **Construction.** Engine construction after recovery (`open.rs` `from_parts`, also after
  `create`) builds the first `CatalogSnapshot` from the recovered history and `Table`s, puts it
  in the cell and gives the commit section the same `Arc`. Recovery's replay works on its own
  `RecoveredTable` map (holding `Table`s) before that; nothing reads the cell during replay.
- `Store`, `apply_and_publish`, `apply_ddl_and_publish` and `Store::apply_commit` are deleted.
  `Store::last_mutation` moves to `Table::last_mutation`. `rank::STORE` and `LockClass::Store`
  are removed, and so is the `assert_not_held` entry in `lock_manifest`. The ADR-0019 lock-class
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
| `lsm_control.rs` `lsm_table` and every `lsm_*` hook | test and measurement hooks | `storage_of(t)` for `lsm_compact_all`, `lsm_freeze`; `table.probe.lsm()` (`// probe:`) for flush, compact, level-0 drain, status, run ids, hooks. `lsm_freeze` takes `maintenance_section()` (drained), reads `visible_ts` under it and passes it as `at` |
| `recovery.rs` replay (`t.lsm` → `spill`), `EngineReplay` tables, `spilling` | replay spills | `Table::storage` |
| `recovery.rs` `RecoveredTable { authority, lsm }` (:57), the `LsmAuthority` import (:44), the hand-over `BTreeMap<TableId, TableAuthority>` (:396) | recovered tables to the engine | `RecoveredTable { def, replay_from, table: Table }`; the map is `BTreeMap<TableId, Table>` |

### Publish-step invariants

Commit apply runs inside `publish_one`, in the flat-combining publish step (ADR-0023 decision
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
- **P1a Representations.** `SyncSet::apply` already calls only writers whose table the
  record touches (synchronous.rs:333–382), but `SyncSet::advance(ts)` then raises every
  attached writer's coverage, densely. Phase 21 deletes the dense `advance`: a writer's
  `RepControl::applied` rises only when it applies a commit, at attach and in catch-up, and it
  is no longer a read bound. `RepShared::covered` (root.rs:261–284) drops `read_ts ≤ applied`:
  an `Attached` writer with a live root covers every `read_ts` in `[lower, visible_ts]`, since
  it has applied every commit to its table since its attach. The reader order becomes
  `read_ts` (Acquire of `visible_ts`) → root → `lifecycle`; the writer order stays data → root
  swap → `visible_ts`. Attach, disconnect, epoch and catch-up rules are unchanged; catch-up
  still uses `applied` as its position. `projection_loom.rs` and the `root.rs` loom models
  are adapted.
- **P4 Infallible, poison on unwind.** `PoisonOnUnwind` wraps the table applies, as today. A
  synchronous representation's unwind disconnects only that representation (ADR-0016).
- **P5 No reads in the section.** `assert_outside_commit_section` is unchanged. The only
  storage calls in the section are `apply`, `schema_changed`, `begin_checkpoint`, `freeze` and
  the probes on `// probe:` lines.
- **P6 Drained holders.** In a drained section, `visible_ts == assigned_ts` and every published
  commit is applied. The checkpoint capture calls `begin_checkpoint(visible_ts, ..)` for every
  table, and dirtiness comes from `Table::last_mutation` and the table's own state. A clean
  table's entry is raised to `C` (`RaiseReplayFrom`), as today.
- **P7 Explicit points in time.** `freeze(at)`, `begin_checkpoint(ts)` and
  `schema_changed(def, ts)` use the caller's timestamp, never `applied_through`. A freeze in a
  drained section uses `visible_ts`, so a flush installs `replay_from = visible_ts` of that
  section, as today. With `applied_through`, a cold table's freeze point would be its last
  write: still correct, but it would replay more WAL than needed. Phase 20 impl note 7 is
  unchanged: the flush makes `freeze_ts` durable first (`LsmEnv::durable`), which for a
  drained freeze point is a no-op sync to `visible_ts` (already durable), and for an apply's
  freeze at an `Async` commit's timestamp is the real sync.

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
   unwind, so it poisons). `ApplySink::apply`'s non-empty `debug_assert` lands with this
   change (item 4a), not with the trait split.
3. Then come the representations, the stream and `visible_ts`, as today.

**Recovery** (`recovery.rs`) already applies records only to the tables they touch
(`by_table`). It switches to `Table` and `chunk_by`. `live()` and `key_taken()` read at
`sink.applied_through()`, which keeps today's meaning: "every replayed record below `ts`
touching the table is applied".

### LSM read path

`crates/rizzdb-lsm` (`run.rs`, `iter.rs`) and `crates/rizzdb-txn/src/lsm.rs`:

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
   - **Flush and compaction** read values through the same accessors and re-encode them. A
     decode failure there fails the job with `StorageCorrupted` and marks the tree corrupt
     (`corruption()`, today's `any_corrupt` path: commits to the table fail fast, review
     13b-11). The value is never re-encoded under a fresh CRC, and nothing panics.
   - **Cache charge.** Fixed at insert: the eager formula's decoded heap (keys, offsets,
     timestamps, values, as an exact upper bound from the framing walk) **plus the raw bytes**,
     which a lazy block keeps. That is about the encoded length (≈ 4 KiB) more per block, so a
     cache of the same capacity holds fewer row blocks; the warm no-regression rows of exit 5
     and the e-shop rows of exit 7 measure the effect.
   - **Column blocks** keep their `Values::Lazy` (Phase 15 decision 9).
   - **Projected decode:** `Block::value_columns(i, slots: &[usize]) -> Result<Vec<Value>,
     String>` decodes only the requested slots. The row codec is sequential (tag, length), so
     it skips the others without allocating. It does not fill the whole-row cell. It serves
     `Projection::Columns` in `multi_get`, `scan` and `key_range`.
2. **Sorted, batched `multi_get`** (`rizzdb_lsm::iter::multi_point_read`):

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
// rizzdb-txn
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

// rizzdb-query `Reader` gains (with these defaults for other readers):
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
- **Batch size.** A chunk can return more rows than the batch still needs. The stream keeps
  the surplus (and the own rows merged with it) in a carry-over buffer and starts the next
  batch from it, so every batch has at most `stream_batch_rows` rows.
- **Locks, pins and retained files.** No engine lock is held between `next()` calls (ADR-0019).
  The stream keeps the `Txn`'s pin (the `Txn` is borrowed). An LSM stream holds its
  `Arc<LsmRoot>` and its merge cursors for the stream's life (`colscan` and the row merge,
  `LsmRowScan`, keep their position in them), so runs retired by flushes or compactions
  meanwhile stay open and
  their files are not deleted until the stream is dropped. Streams borrow the `Txn`, so this
  is bounded by the `Txn`'s life, as a pinned snapshot already is.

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
  - `p21-pre-1..3` at the script-only commit that adds the suite, before work item 1;
  - `p21-post-1..3` at the commit of item 9.

  Every criterion compares medians of three. About $2.5 in total, within the decision log's
  limits.
- **`lsm-reads` gains two operations:** "100 gets by RowId" (100 sorted random present
  `RowId`s, one `get` each) and "multi_get of 100 RowIds" (the same ids, one `Txn::get_many`).
  The pre-phase binary does not have them. Their criterion compares them within one post run.
- **New public reads used by the bench:**
  - `Txn::get_many(t, &[RowId]) -> Result<Vec<(RowId, Row)>>`: sorted and deduplicated
    internally, with the overlay;
  - `Txn::get_many_columns(t, &[RowId], &[ColumnId]) -> Result<Batch>`.
- A developer-VM run before and after is a sanity check only, not the criterion.
- **Results** go in `docs/archive/experiments/phase-21-results.md`, with the Phase 18 medians alongside.

## Test plan

- **Unit, per implementation** (`reference.rs`, `columnar.rs`, `lsm/tests.rs`):
  - `multi_get` against `get` per id: random sorted subsets with absent, deleted and updated
    ids, at random covered `ts`, both projections;
  - `scan` with ranges, projections and filters against today's `scan_chunk` plus client
    filtering;
  - `key_range` against the reference.

  The existing `assert_reads_equal` and `assert_column_scans_equal` LSM-vs-reference harness
  is extended (exit 5 correctness).
- **Lazy decode** (`rizzdb-lsm`):
  - **Property test:** arbitrary bytes and arbitrary valid blocks with flipped bytes and the
    CRC recomputed. `Block::decode` plus every `value` / `value_columns` access never panics
    and returns `Ok` or `Err`.
  - **Projected and whole decodes agree** on valid blocks.
  - **Corrupt value under a valid CRC:** an engine `get` and `multi_get` return
    `StorageCorrupted` naming the run file and block offset, and the engine is not poisoned.
    A compaction over that run fails, `corruption()` reports the tree, a commit to the table
    fails fast with `StorageCorrupted`, and no new run holds the value. New cases in
    `tests/read_errors.rs`.
  - **Read faults** (`read_errors.rs`): every existing test passes unchanged with `with_faults`
    wrapping reader, sink, GC and durable.
- **Batched point read:** `multi_point_read` equals a `point_read` per key over random trees
  (memtables, frozen memtables, L0 overlap, deeper levels, tombstones, versions above `at`).
  Its block-touch counter equals the number of distinct blocks holding the keys (exit 5 blocks
  criterion, deterministic).
- **Touched-only apply** (exit 3):
  - A probe counts `apply` calls per table. With 1 and with 200 tables, a commit touching
    tables {3, 7} calls exactly those two. DDL calls none. `ALTER TABLE` calls
    `schema_changed` once.
  - **Representation writers:** in the same 200-table test, 20 tables carry an index (two
    of them a projection too). A commit touching tables {3, 7} calls exactly their writers;
    the other writers' `applied` does not change, and index lookups on them at the new
    `visible_ts` are still covered (no `NotCovered`, no wait).
  - **Cold table WAL truncation:** table A is written once; then B is written and
    `checkpoint_flushing` runs 10 times (on reference storage, plain checkpoints, with enough
    WAL volume between them, ≥ `checkpoint_wal_bytes`, that the WAL rolls). After them the WAL
    segments below A's write are deleted and A's `replay_from` equals the last checkpoint's
    `C`. LSM and reference.
  - **Freeze points:** after `checkpoint_flushing` on a cold LSM table, the flush-installed
    `replay_from` equals the drained `visible_ts` of the freeze's section, not the table's
    `applied_through`.
  - **Schema check on the section's catalog:** `ALTER TABLE … ADD` after `begin`, then a put →
    `SchemaChanged` (review finding 1).
- **Model differential** (`tests/differential.rs`):
  - the `EngineTarget` gains operations `get_many`, `get_many_columns`, `table_columns`
    (stream, random `stream_batch_rows` 1–64), `rows` and `scan_range`, compared with the
    model at the same snapshot;
  - histories over 2–8 tables where most commits touch one table;
  - all three storages, plus `RIZZDB_LSM_TINY` (exit 8).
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
- **Streaming** (`rizzdb-query`):
  - **Property test:** random tables and queries (`GROUP BY`, all aggregates, NULLs,
    residuals, `ORDER BY`, `LIMIT`), streamed with `stream_batch_rows` ∈ {1, 7, default},
    give results equal to the collected one-batch path (exit 6).
  - **Counting `Reader`:** an aggregate over 100 000 rows never holds more than one batch, and
    `LIMIT 10` without `ORDER BY` pulls at most one batch beyond the tenth row.
  - **Read fault at batch k:** the error is returned, nothing is poisoned, and the `Txn` stays
    usable.
  - **Pin excluded mid-stream:** the next `next()` returns `SnapshotTooOld`.
- **check-disallowed:** a `TableProbe` call (`.probe.`, `.probe()`) in `crates/rizzdb-txn/src`
  non-test code without a `// probe: <why>` marker on the line or the line before fails the
  script. Its fixture proves that the check fires (exit 2).
- **Measurement:** the gateway suite `reads` (exits 5 and 7).

## Decisions

Taken by agent judgment under the P2 delegation; each with its reason. Summarized in the P2
decision log, row 11.

1. **A fifth trait, `TableStorage`, for background LSM work**, rather than putting flushes and
   compactions on `DurableComponent`. They are storage scheduling, not the manifest-component
   protocol, and only LSM tables have them. With `Option<Arc<dyn TableStorage>>` the engine
   asks "does this table have background storage" without naming the type.
2. **`TableProbe` is compiled in every build, `#[doc(hidden)] pub`, with a marker check**, not
   `#[cfg(any(test, feature = "testing"))]`. The integration tests and the bench use
   `version_count` and the LSM hooks, and decision log row 9 rejected a feature flag for the
   same reason. The marker check gives the "test-only" guarantee for engine code.
3. **The coverage upper bound becomes `visible_ts`** instead of a per-table watermark raised
   for every table. That is the only way the apply is O(touched) (ADR-0024 decision 3). The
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
8. **Measurement on the gateway, three runs pre and three post**, rather than against Phase
   18's numbers. Phases 19 and 20 changed the engine since; Phase 18 medians are reported for
   context only. Latency gates are no-regression; gains are gated only where a deterministic
   counter states them (blocks touched, values decoded, apply calls) or within one run (multi
   get against single gets).
9. **Streaming stops at the `Reader`/executor boundary.** `ResultSet` stays materialized, and
   aggregates' results are small. Streaming results to callers belongs with the P3 operator
   tree.
10. **Synchronous representations get the same touched-only rule** (review finding 2): their
    coverage upper bound is `visible_ts`, and the dense `advance` goes. Leaving it would keep
    O(attached representations) per commit in the section and the hidden read bound ADR-0024
    removes for tables.
11. **The sequence step's schema check reads the section's catalog snapshot** (review finding
    1): it must see DDL newer than the `Txn`.

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-21/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1a | Traits and `Table` (`table.rs`), `FullStateDurability` rename; reference and columnar implementations (method moves); `Store` holds `Arc<Table>`; reads keep today's shapes behind the new names (`scan` cursor wraps `scan_chunk`); apply still reaches every table | Full DoD; `cargo nextest list` unchanged except renamed unit tests (listed in notes) | Phase 20 | Implemented | d404ba4 |
| 1b | LSM implementation of the traits (method moves from `impl Authority for LsmAuthority`); `Authority` deleted | Full DoD incl. `RIZZDB_LSM_TINY` | 1a | Implemented | 3460305 |
| 1c | `FaultyAuthority` on `TableReader`, `ApplySink`, `Gc`, `DurableComponent` (`Table::with_faults`); `TableProbe` and the `// probe:` marker check with its fixture | `read_errors.rs` unchanged and green; check-disallowed fixture fires | 1b | Implemented | a2eb9cb |
| 2 | `lsm_tables` removal: `TableStorage`, `LsmProbe`; every [bypass site](#every-lsm_tables-bypass-and-its-replacement) switched, recovery included | Exit 2 (`rg` checks); storage tasks, stalls and help tests unchanged | 1c | Implemented | ca1e664 |
| 3 | Catalog snapshot: `CatalogSnapshot` in a `RootCell`, the section's copy, construction after recovery, `Txn` holds its snapshot, sequence-step schema check on `section.catalog`, `Table::last_mutation`, `Store` and `LockClass::Store` deleted | Exit 4; loom DDL model; `SchemaChanged` after `ALTER`-after-`begin` test; work-bound class list | 2 | Implemented | 17d3b48 |
| 4a | Touched-only table apply: `Pending.tables`, `chunk_by` apply, non-empty `apply` assert, no DDL apply, coverage `[lower, visible_ts]`, `Txn::guarded` upper assert, `freeze(at)`, `schema_changed` at `ts`, `begin_checkpoint` `<=`, `latest` at `applied_through` | Exit 3 (table applies); P1–P3, P5–P7 tests (apply count, freeze points); loom P2 | 3 | Implemented | f0af5f1 |
| 4b | Touched-only representations: dense `SyncSet::advance` deleted, `RepShared::covered` without `read_ts ≤ applied`, reader order, loom models adapted | Exit 3 (writer calls with indexed tables); P1a; projection and index loom models | 4a | Implemented | 234cde0 |
| 4c | Recovery on `Table` (`chunk_by`, `applied_through` reads); crash-loop driver with multi-table transactions and a cold table; cold-table WAL test | Crash-loop campaign 200 seeds × storage × sync/50 % async (exit 8); cold-table WAL test | 4b | Implemented | cdc39a4 |
| 5 | `TableReader` reads: `multi_get`, `scan` (range, projection, filter), `key_range` cursors on reference and columnar (chunked holds); engine callers switched (index lookups and scans, facet rechecks, scans, `Txn::scan_chunk`); `Txn::get_many`, `get_many_columns` | Unit and differential read tests; work bound for `multi_get` and cursors; `column_scan` and `scan_chunk` gone | 4c | Implemented | f485923 |
| 6 | LSM lazy entries decode, `value_columns`, `Result` value access (cursors, flush, compaction → `corruption()`), `entry_values_decoded` counter, cache charge, `read_into` (`StdVfs`, `SimVfs`, `CheckedVfs`), block buffers | Lazy-decode property test; corrupt-value read and compaction cases; projected = whole decode; `read_into` unit tests per `Vfs` | 5 | Implemented | fe74f2e |
| 7 | LSM `multi_point_read`, `LsmAuthority::multi_get`, `key_range` through batched row reads, LSM `scan` projection | Batched-read equality and block-count tests; LSM-vs-reference harness | 6 | Implemented |  17d3fa9 |
| 8a | `BatchStream` with carry-over buffer, `Txn::table_columns`, `Txn::rows`, `stream_batch_rows`, `colscan` `examined_through`, overlay; `scan_table_columns` collects | Stream tests (batch bound, overlay, read fault, excluded pin); differential stream ops | 5 | Implemented |  4695bed |
| 8b | `Reader` stream methods, streaming executor (aggregator, LIMIT stop), `Trace::batches` | Exit 6 property and counting tests; existing query tests unchanged | 8a | Implemented |  60ebcd4 |
| 9 | Measurement: suite `reads` (script-only commit first), runs `p21-pre-1..3`; `lsm-reads` new operations and counter; runs `p21-post-1..3`; `phase-21-results.md` | Exits 5 and 7 met, or the miss recorded and taken back to design | 7, 8b | Implemented (three misses recorded, note 35) | 7b6471b, 4249619, 0cf791e, this close |

Item 9 starts first with a script-only commit (`Work-Item: phase-21/9`) that adds the suite
`reads` to `gce-startup.sh`; `p21-pre-1..3` run at that commit, before item 1a lands. Each
item is meant to stay within about 500 changed lines; one that grows past it is split again
and the split is recorded in the implementation notes. The
`lsm-reads` operations added later are compared within the post runs only.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

1. **Item 1a: the fault wrapper moves early.** Once the reference and columnar tables stop
   implementing `Authority`, `FaultyAuthority` (which wrapped an `Arc<dyn Authority>`) cannot
   wrap them. So item 1a already replaces it with `FaultyTable` and `Table::with_faults`
   (in `testing.rs`), wrapping `reader`, `sink`, `durable` and `gc`; the probe is not
   wrapped. Item 1c keeps the `TableProbe` marker check and its fixture. As before, a faulted
   full-state `write_checkpoint` allocates the file id and then fails as a chunk read would;
   it does not route the inner table's chunk reads through the wrapper. `read_errors.rs` is
   unchanged.
2. **Item 1a: `TableProbe` is defined in 1a.** `version_count`, `key_count`, `latest` and the
   P0 checks need a home once the reference stops implementing `Authority`. Traits have no
   shared default across them, so `TableProbe::latest` is required, and the implementations
   call `table::latest_rows(reader, applied_through)`.
3. **Items 1a–1b: transitional `Authority`.** The LSM table keeps `impl Authority` until 1b.
   Blanket implementations in `authority.rs` (`impl<A: Authority> TableReader for A`, and the
   same for the other four traits) give it the new traits, so `Table::new` takes it like any
   other table. 1b deletes them.
4. **Item 1a: the shape of `TableReader` until item 5.** It has `lower`, `get`,
   `get_by_key`, `key_owner` and `scan`, plus three `#[doc(hidden)]` transitional methods,
   `scan_chunk`, `scan_key_range` and `column_scan`, which engine callers still use until
   item 5 removes them. The default `scan` wraps `scan_chunk` for `Projection::Rows` without
   a filter, and `column_scan` for `Projection::Columns` over the whole table. Other shapes
   return `Unsupported`. Until item 5, `examined_through` is the resume point, or the last
   returned row at the end of the table. `multi_get` and `key_range` come with their
   implementations in item 5: their `Fetched::Rows` carries version timestamps that `get` and
   `scan_key_range` do not return, so a wrapper default could not fill them.
   `scan_in_chunks` is now `table::read_all`, which reads through the `scan` cursor.
5. **Items 1a–3: interim `Table`.** `Table::new(id, a)` has no `storage` argument until
   item 2, and `Table` has no `last_mutation` until item 3. `Store::tables` holds
   `Arc<Table>`, and `Store::add_table` takes one. `TableAuthority` becomes `{ table:
   Arc<Table>, lsm }` until item 2. `Table::coverage()` is `[reader.lower(),
   sink.applied_through()]`, which equals today's coverage while every commit still reaches
   every table; item 4a replaces it. Unit tests read an implementation's coverage through
   `table::coverage_of` (`[lower, applied_through]`).
6. **Item 1a: no unit test renamed.** `cargo nextest list --workspace` is identical before
   and after (862 tests).
7. **Item 1b: the LSM harness.** `lsm/tests.rs` drives the LSM and reference tables through
   a local `Storage` trait (the five table traits together) in place of `&dyn Authority`.
   `ColumnScan` and `ColumnChunk` stay public until item 5 merges them into `ChunkedRead`.
8. **Item 1c: the probe-marker check.** `scripts/check-disallowed.sh` reports a `TableProbe`
   use in `crates/rizzdb-txn/src` outside test code that has no `// probe:` on the line or the
   line before. A use is a `.probe` not followed by an identifier character (call, split
   chain, borrow, clone, path-call argument, move), or a `probe` field shorthand
   (`{ probe, .. }`). Test code is an item under `#[cfg(test)]` or `#[cfg(all(test, …))]` at
   any indentation, up to its closing brace (brace depth; strings are not parsed). The script
   fails on an empty file list. Its fixture `tests/fixtures/probe/calls.rs` (never compiled)
   must yield exactly its `// VIOLATION:` lines, including a chain split by rustfmt, `&t.probe`
   and engine code after a test module. The engine's marked uses are `Engine::key_index_len`,
   `Engine::version_count`, the two P0 checks of the debug cross-check,
   `EngineInner::with_lsm_probe` and `Table::with_faults` (it moves the probe unwrapped). Since
   `FaultyTable` moved in 1a (note 1), item 1c only adds the check; `read_errors.rs` is
   unchanged since Phase 20. The slot-read check above keeps its older exemption rule (the
   rest of the file after the first test module).
9. **Item 2: `Table` handles are `Arc`s.** `EngineInner::new_authority` and
   `open_authority` return `Arc<Table>`, and recovery's `RecoveredTable { def, replay_from,
   table }` and its hand-over map hold `Arc<Table>` instead of `Table`. The re-persist's
   `CapturedTable` shares the handle with the engine's store.
10. **Item 2: `freeze(at)` before item 4a.** Every caller passes the `visible_ts` of its
    drained maintenance section: the storage step's age and budget freezes,
    `checkpoint_flushing` and `lsm_freeze`. While every commit still reaches every table,
    `at` equals the table's `applied_through`. The LSM implementation `debug_assert`s that
    and freezes as before; item 4a makes it freeze at `at`.
11. **Item 2: lookups before item 3.** `storage_tables`, `storage_of` and
    `has_storage_tables` read the store under its read lock (the removed map had a leaf lock
    of its own). No caller holds a lock that ranks after the store lock. Item 3 replaces this
    with one snapshot load. `LsmProbe` stays `pub` (`#[doc(hidden)]`): its signatures use
    only public types, so the allowed deviation was not needed. The engine reaches it only
    through `EngineInner::with_lsm_probe`, on a `// probe:` line.

12. **For item 5: `FaultyTable` must forward the new reads.** It relies on the default
    `TableReader::scan`, which goes through its faulted `scan_chunk` and `column_scan`. When
    item 5 removes those, `FaultyTable` must implement `scan`, `multi_get` and `key_range`
    by forwarding to the wrapped reader after `check_read()` (and check it before every
    `next_chunk` of the returned cursor, as `FaultyScan` does), so `read_errors.rs` keeps
    failing every read path.
13. **Item 3: `store.rs` becomes `catalog.rs`.** `CatalogSnapshot` keeps the old `Store`'s
    interface: `catalog`, `tables`, `table(t)`, `add_table` (on the next snapshot) and
    `apply_commit`. `catalog::publish(visible, ts, apply, before_publish)` is the publish
    step's order (apply, representations and stream, `visible_ts`). `catalog::swap_for_ddl`
    advances the current tables and then sets the section's copy and the cell. After it,
    `EngineInner::publish_ddl` runs `before_publish` (`schema_changed`, representation maps,
    stream) and stores `visible_ts`. It returns the previous snapshot, which each DDL drops
    after its section. Until item 4a the DDL still advances every table (`apply_ddl`) and the
    commit apply stays dense: the coverage upper bound is still `applied_through`. Item 4a
    deletes both. The loom models (`catalog.rs`) run on the cell with the same functions.
14. **Item 3: readers.** `Txn::new` loads the snapshot after the pin's `visible_ts`, and
    every catalog read of the `Txn` (`resolve`, `authority_of`, `conformer`, the index and
    projection queries, `prepare`'s key extraction) uses it. The sequence step's
    `SchemaChanged` check reads `section.catalog`. The new test
    `schema_evolution::a_put_after_an_add_after_begin_fails_on_every_storage` covers it.
    Engine accessors (`table`, `tables`, `storage_*`, stats) load the cell once per call
    (`EngineInner::catalog_snapshot`). The checkpoint capture reads `section.catalog`.
15. **Item 3: lock classes.** `LockClass::Catalog` takes `Store`'s place in `LockClass::ALL`
    (still 9 classes) and has rank `ROOT`. Rank 5 is left unused rather than renumbering the
    others. `lock_manifest` asserts that neither the commit mutex nor a table lock is held.
    `work_bound::every_hold_outside_the_commit_section_is_bounded` asserts that the catalog
    class is taken and reports no work. `Table::last_mutation` (an `AtomicU64`, raised with
    `fetch_max` by `Table::note_mutation`) replaces `Store::last_mutation`.
16. **Item 4a: the apply.** `catalog::apply_commit(tables, record, prevs)` is the publish
    step's apply: `chunk_by` runs zipped with `Pending::tables`, one reused `Applied` vector,
    an `assert!` on a run without its handle, and `Table::note_mutation` per run. DDL records
    carry no tables, and DDL calls no `apply`. Every implementation `debug_assert`s a
    non-empty slice. The full-state durability notes every apply's timestamp.
17. **Item 4a: coverage.** The per-table `check_covered` upper asserts (reference, columnar,
    LSM) are deleted, and so is `Table::coverage`. `Engine::coverage(t)` is `[reader.lower(),
    visible_ts]`, with `visible_ts` read first. `Txn::guarded` `debug_assert`s `read_ts <=
    visible_ts`. The lower bound of a cold table may pass its `applied_through` after a prune;
    nothing asserts their order. The unit test
    `reference::tests::reads_outside_coverage_panic_in_debug_builds` (its panic no longer
    exists) is replaced by `reads_above_applied_through_see_the_last_commit`, the only change
    to `cargo nextest list` apart from the new tests. The LSM equivalence proptest no longer
    applies empty slices for "a commit of another table" and reads up to its model's
    `visible_ts` (`now`).
18. **Item 4a: points in time.** The LSM table freezes at `TableStorage::freeze`'s `at`
    (`freeze_at`; the inherent `freeze()` at `applied` is test-only). `schema_changed`
    freezes at the DDL's `ts`, and `begin_checkpoint` `debug_assert`s `applied <= ts`.
19. **Item 4a: tests.** `tests/touched_apply.rs` covers the touched-only apply and the freeze
    points. The apply count uses `TableProbe::sink_calls` (a new `#[doc(hidden)]` probe,
    counted by the reference table, read through `Engine::sink_calls` on a `// probe:` line):
    with 1 and 200 tables, a commit touching {3, 7} (table 0 with one table) applies exactly
    those; `CREATE TABLE`, `CREATE INDEX` and `CREATE PROJECTION` apply none; `ADD COLUMN`
    calls `schema_changed` once, on its table. The freeze-point test writes an LSM table once,
    then writes another table. Both `lsm_freeze` with `lsm_flush` and `checkpoint_flushing`
    then install `replay_from` = the drained `visible_ts`. The loom model
    `loom_two_table_commit_is_atomic_for_readers` reads a third, untouched table
    concurrently and checks that it was never applied (P2). The DDL loom model checks that DDL
    applies no table. The representation writers of untouched tables (exit 3's second half)
    are item 4b.
20. **Item 4b: representations.** `SyncReps::apply` raises a writer's `applied` right after
    that writer applied the record (only writers whose table it touches), and
    `SyncReps::advance` is deleted, together with DDL's four calls of it. `RepShared::covered`
    loads root, then `lifecycle`, and covers every `ts ≥ lower` of an `Attached` live root.
    Its caller guarantees `ts ≤ visible_ts` (P1a). Its `Err(Some(..))` diagnostic is
    `[lower, max(lower, applied)]`. `RepShared::coverage`, `IndexShared::coverage` and the
    engine's `projection_coverage`, `index_coverage` and `wait_for_*` take or load
    `visible_ts` first and report `[lower, visible_ts]`. `Engine::rep_applied` (test only)
    reads a writer's catch-up position. Loom: `loom_reattach_never_mixes_roots` (handover)
    and `loom_disconnect_never_claims_coverage` (synchronous) now model `visible_ts`, and
    their readers ask only at or below a `visible_ts` they loaded. The other representation
    models (`projection_loom.rs`, `root.rs`, `loom_read_guard`) advance only after applies to
    their table and pass unchanged. The unit test
    `synchronous::tests::applies_in_commit_order_and_advances_on_every_commit` becomes
    `applies_in_commit_order_and_advances_only_with_its_table` (a renamed test). The new
    `touched_apply::a_commit_calls_only_the_writers_of_its_tables` covers 200 tables, 20
    indexes and 2 projections. A commit touching {3, 7} gives 2 index and 1 projection writer
    calls (`SyncStats::applies`), leaves the other writers' `applied` unchanged, and lookups
    on every index at the new `visible_ts` answer at once.
21. **Item 4c: recovery.** Replay applies each `chunk_by` run whose table's component
    replays the record (one reused `Applied` vector, a write-set order `debug_assert`), then
    spills through `Table::storage`. `live()` and `key_taken()` already read at
    `sink.applied_through()`.
22. **Item 4c: crash loop.** The driver (`crates/rizzdb-bench/src/crash.rs`) creates a side
    table and a cold table after `setup`. The cold table gets one row and is never written
    again. About 30 % of the driver's commits also insert one side row keyed by the commit's
    timestamp, chosen by a separate RNG stream so the driver's own choices stay unchanged.
    Every recovery checks that the side table holds exactly the keys at or below the
    recovered `visible_ts` (lost `Async` suffixes and the in-flight commit included) and
    that the cold table holds its row. The install and checkpoint content checks compare
    every table. The new workload moved the halt points, so the coverage pins of
    `tests/crash_loop.rs` were searched again (`release-checked`, `rizzdb-experiment crash`)
    and are recorded in its doc comments. The plain reference seed is 27 (was 23), the LSM
    seed 439 (was 374), and the async pins are 41 (reference, was 25), 4 (reference
    preallocated, was 0), 5 (LSM, unchanged) and 33 (LSM preallocated, was 16). After the
    review's side index (review finding 7 of items 3–4c), the reference async pins moved
    again, to 3 and 18 (preallocated). The others still qualify.
23. **Item 4c: campaign** (`release-checked`, `rizzdb-experiment crash --rows 300
    --iterations 3 --async-percent 0|50 --storage reference|lsm`, seeds 0–199 each: 800
    loops, 2 400 recoveries): no failure.
    - Reference, sync: 34 recoveries at `A + 1`.
    - Reference, 50 % async: 205 with `Async` loss, 11 torn groups, 23 at `A + 1`.
    - LSM, sync: 6 at `A + 1`, 280 620 installed LSM components checked.
    - LSM, 50 % async: 169 with `Async` loss, 2 torn groups.
    Column-primary storage was not part of the campaign (its CI loop runs).
    Rerun after the review's side index (same command, 800 loops): no failure. Reference: 31
    and 16 at `A + 1` (sync, async), 203 with `Async` loss, 11 torn groups. LSM: 3 and 1 at
    `A + 1`, 172 with `Async` loss, 2 torn groups. 82 690 derived files checked in total.
24. **Item 4c: cold-table WAL test.**
    `touched_apply::a_cold_table_does_not_hold_the_wal_back` runs on reference storage (plain
    checkpoints) and on LSM storage (`checkpoint_flushing`). It writes table A once, then 10
    rounds of about 12 KiB to table B, each followed by a checkpoint, with 4 KiB WAL
    segments. A's `replay_from` is the last checkpoint's `C`, the first remaining WAL
    segment starts above A's write, and a reopen replays nothing.
25. **Item 5: one implementation of the chunked reads.** `chunked.rs` builds `scan`,
    `key_range` and `multi_get`, with projection and filter, over three hold primitives of a
    storage (`ChunkSource`):
    - `row_chunk`: at most `max` chains of a `RowIdRange`, the last one examined, and
      whether more remain (exact, so no trailing empty chunk);
    - `key_chunk`: at most `max` keys after a key;
    - `ids_chunk`: one batch of point reads.

    The reference, columnar and LSM tables implement them. `TableReader` now has its final
    shape. `ColumnScan` and `ColumnChunk` are gone: `colscan` implements `ChunkedRead` and
    already reports `examined_through` (the last sequence it merged). `scan_chunk`,
    `scan_key_range` and `column_scan` left the trait. `table::scan_chunk` serves the chunk
    APIs `Txn::scan_chunk` and `EngineSource`. Two deviations: a filter with
    `Projection::Rows` is `Unsupported`, because only a `Projection::Columns` carries the
    reader's definition that reads the filter column of rows of every shape; and the
    `max == 0` error now reads "a chunk of 0 items".
26. **Item 5: the LSM table until item 7.** `multi_get` reads row by row, one root per
    `work_batch` ids. `key_range` loads one root for both trees per chunk and reads each
    owner's row on its own. `scan` with `Projection::Columns` over the whole table is
    `colscan`; over part of a table it walks the row tree.
27. **Item 5: engine callers.**
    - Index lookups use `multi_get(Rows)`; `index_scan`'s store fetch uses `multi_get`
      projected to its columns. A missing id is `missing_index_row` via `first_missing`.
    - The dirty rechecks of lookups and facets use one projected `multi_get` of the indexed
      column (`Txn::dirty_matches`), and so does the facets' own-write subtraction.
    - These run one scan cursor each: the index build, the settle scan, the projection build,
      `latest_versions` and the full-state checkpoint writer (`push_all` is fed by the
      cursor).
    - `scan_range` uses the `key_range` cursor, and `scan_table_columns` uses
      `scan(Columns)`.
    - New public reads: `Txn::get_many` and `get_many_columns` (sorted and deduplicated, with
      the write-set overlay).

    `FaultyTable` forwards `multi_get`, `scan` and `key_range`, and checks the fault before
    each cursor chunk (note 12).
28. **Item 5: tests.**
    - The LSM-vs-reference harness adds `multi_get` against a `get` per id (every 1st, 2nd
      and 3rd id, absent and never-allocated ids included, both projections), partial
      `RowId` ranges projected and filtered, and `key_range`.
    - `work_bound::multi_get_and_cursors_are_bounded`: `get_many` of 5 000 ids, a key range
      and a scan, at most `work_batch` items per hold.
    - `differential::batched_reads_match_the_model_on_every_storage`: 600 histories on
      reference, LSM and column tables, with DDL in between. It uses the model harness's new
      `Op::GetMany` (`get_many_ratio`; at 0 no number is drawn, so existing histories are
      unchanged), which reads every `step`-th `RowId` the history's inserts returned plus one
      never allocated, whole or projected to `id, category`.
    - Item 5 is about 1 300 changed lines, above the ~500 guideline. It is kept as one
      commit: the trait change and its three implementations do not compile apart.
29. **Item 6: lazy entries blocks.**
    - Only row-tree blocks decode lazily. Key-tree values are owner ids of 12 bytes: they
      stay eager, with nothing to save.
    - `Block::decode` copies the bytes once; the read path hands over its buffer
      (`decode_owned`). `RunHandle::read_block` and `read_raw` size the buffer from the
      index entry and fill it with `read_into`; a short read is `StorageCorrupted`.
    - `value_columns` returns `Result<Option<Vec<Option<Value>>>, String>`: `None` for a
      tombstone, and per slot `None` past the row's width (an older, narrower row), as
      `Row::slot` reads it. When the whole value is already decoded (or failed), it answers
      from the cell, error included; otherwise it decodes the slots without filling the cell.
    - `RunCursor` decodes the value when it moves onto an entry (`seek`, `advance`), so the
      error surfaces from the move and `entry()` stays infallible. Flush and compaction read
      through it; a failed value fails the job and marks the tree corrupt (the
      `any_corrupt` path).
    - `entry_values_decoded` counts value decodes, whole and projected, of blocks read
      through a cache (`BlockCache` holds the counter; `LsmStats` reports it).
    - `StdFile::read_into` loops `pread` until the buffer is full or the file ends, and reads
      nothing at offsets past `i64::MAX` (where `pread` returns `EINVAL`; `read_at` returns
      empty there too).
    - Tests: `rizzdb-lsm/tests/lazy_blocks.rs` (totality on arbitrary bytes and on
      flipped-byte blocks with the CRC recomputed, projected = whole decode, a corrupt value
      under a valid CRC through `get` and cursors); `read_into` in `vfs_contract.rs` (StdVfs,
      SimVfs) and in `checked_vfs.rs`. The engine case is
      `lsm_campaign::a_corrupt_value_under_a_valid_crc_fails_at_access`, beside its
      CRC-mismatch twin, whose setup it shares, instead of `read_errors.rs` (whose tests
      inject faults rather than corrupt files). It checks `get`, `get_many`, no poisoning,
      the compaction marking the tree corrupt (`lsm_status().corrupt`, the public face of
      `corruption()`), the commit failing fast and that no other run holds the value.
30. **Item 7: batched point reads.**
    - `multi_point_read` keeps the spec's signature; `multi_point_read_projected` adds the
      slots of a projected read, and the spec's function calls it with none. A projected
      run value comes back as a sparse `Row` (`run::sparse_row`): the requested slots in
      place, `Null` elsewhere, and as wide as the stored row up to the first slot past it,
      so `Row::slot` reads every requested slot as on the whole row (defaults included).
      Memtable values are already decoded and stay whole.
    - Memtables are read with `newest_at` per unresolved key, not an ordered cursor: a
      memtable lookup is an in-memory search, and a cursor saves nothing there.
    - Runs: `RunHandle::get_sorted` (key range and Bloom filter per key, counted as in
      `get`; the index search gallops forward from the previous key's block,
      `Index::search_from`; the current block is reused). `Levels::get_sorted` visits
      level 0 newest first and each deeper level once, its pending keys grouped by the run
      covering them in one forward walk.
    - `LsmAuthority::multi_get` loads one root and does one batched read for all ids (the
      LSM table holds no lock, so the work bound does not split it). `ids_chunk` and
      `key_chunk` use it per chunk; `key_chunk` walks its keys first, then reads their rows
      in one batched read of the same root and emits in key order (a missing row is still
      `missing_row`). `ChunkSource::key_chunk` gained the projection's slots; the reference
      and columnar tables ignore them.
    - LSM scan projection: `colscan` decodes only the scanned slots of entries blocks
      (`value_columns`). A projected scan of part of the `RowId` space still walks the row
      tree's merge cursor, which decodes whole values; no engine path reads that shape.
    - Tests: the tree harness (`rizzdb-lsm/tests/tree.rs`) compares `multi_point_read`, whole
      and projected, with a `point_read` per key for every key, every second and every
      third, over random histories (memtables, frozen memtables, overlapping L0, deep
      levels, tombstones, versions above `at`). `lazy_blocks.rs` checks that a batched run
      read touches exactly the distinct blocks holding its keys and decodes one value per
      found put. The LSM-vs-reference harness adds projected key ranges in chunks of 1, 2
      and 5. `lsm_campaign::batched_reads_touch_each_needed_block_once` uses standard
      settings and a cold cache: a key range of 100 touches 4 blocks (bound 10), `get_many`
      of 100 consecutive ids 3, and 100 `get`s 100.
31. **Item 8a: batch streams.**
    - `BatchStream` (`batch_stream.rs`) holds one `scan` cursor of the table:
      `Projection::Columns` for `table_columns`, `Projection::Rows` for `rows` (the rows
      read through `Row::slot`, so every column of the snapshot's definition). Each chunk of
      `work_batch` items is merged with the write set's own rows up to its
      `examined_through` (all at the end). Full batches wait in a queue; the batch being
      filled is the carry-over. A stream yields at least one batch (an empty table: one
      empty batch) and no trailing empty one.
    - Signature deviation: `table_columns` takes `columns: &'t [ColumnId]` and
      `filter: Option<&'t ValueRange>`, borrowed for the stream's life, because the
      stream's cursor borrows them (`Projection::Columns`). Callers hold them in their plan.
    - Every `next()` runs under the read guard, even when its batch is already buffered,
      so a pin excluded between calls reports `SnapshotTooOld`. After an error the stream
      ends.
    - `scan_table_columns` collects the stream; the old one-pass merge is gone.
    - Tests: `tests/batch_stream.rs` (reference, LSM and column tables, read-write with own
      updates, deletes and inserts and read-only, whole and projected and filtered, 64-row
      batches over 50-item chunks: every batch but the last full, equal to the overlaid
      `scan`; edges: an empty table, exactly two batches); `read_errors.rs` (a read fault
      at open or from `next()`, then the end; an excluded pin between two `next()` calls).
      The differential stream op: `EngineTarget::scan` checks `Txn::rows` against
      `Txn::scan` on every scan of every history, and `differential.rs` streams 3-row
      batches.
32. **Item 8b: the streaming executor.**
    - `Reader::table_columns` and `Reader::rows` return `Batches<'r>` (a boxed iterator)
      and, like `Txn::table_columns`, borrow `columns` and `filter` for `'r`. The defaults
      are the one collected batch (`scan_table_columns`; `scan` as a batch of every column).
    - `scan()` returns `Input::One` or `Input::Stream`; `Scan::RowFull` streams `rows()` and
      keeps the plan's needed columns.
    - The `Aggregator` serves every aggregate, one batch or many: a `BTreeMap` from group key
      to group index, counts, typed `Sums`, and running `MIN`/`MAX` that keep the first
      minimum and the last maximum, as `Iterator::min`/`max` did over the member lists
      (gone). Each batch is folded and dropped before the next is pulled.
    - A non-aggregate stream of one batch takes the one-batch path unchanged (so its moved
      and gathered output columns are as before). With more batches, the selected rows are
      appended into one batch, which is then ordered, limited and emitted. Without
      `ORDER BY`, a `LIMIT n` stops pulling once `n` rows are selected.
    - `Trace::batches` counts the scan batches consumed (1 for a one-batch scan).
    - Tests: the query differential (`rizzdb-query/tests/differential.rs`, 3-row stream
      batches) runs the forced row and table-columns plans streamed and over a `Collected`
      reader (the `Reader` defaults), and requires exact equality, in all four suites
      (118 958 streamed batches in 31 443 queries of the main suite on 2026-11-15; minimum
      29 000). `tests/streaming.rs` counts with a synthetic reader: every row shares one
      `Arc<str>` sentinel, so its strong count at each pull is the number of rows still
      held (a counting allocator would need `unsafe`, which the workspace forbids). An
      aggregate over 100 000 rows in 1 000-row batches pulls 100 batches and holds none of
      them at any pull, on both streamed paths. `LIMIT 10` without `ORDER BY` pulls 2 of the
      100 batches; with `ORDER BY` all 100.
33. **Review of items 5–8b.**
    - The LSM table's row-tree reads (`scan` with `Projection::Rows`, and projected scans
      of part of the `RowId` range) now use `LsmRowScan`: one root and one `MergeCursor`
      for the read's life, the key read past a chunk's end carried to the next chunk.
      Before, every chunk loaded a root and seeked a new cursor, re-reading each source's
      boundary block. `ChunkSource::row_chunk` stays (one-chunk reads) and shares the walk.
    - `Reader::rows` takes the needed columns (`rows(t, columns)`), served by the new
      `Txn::rows_columns`: the row path builds only those columns. `Txn::rows(t)` keeps
      every column.
    - `multi_get` and `multi_point_read` check that their ids or keys are strictly ascending
      with an `assert!` (one pass; cheaper than sorting and deduplicating).
    - `Fetched::into_rows` panics on a projected read instead of returning nothing.
    - `RunCursor::entry` is `None` after a move that failed on a corrupt value.
34. **Item 9: resident cache charge (gateway regression of p21-post-1/2).** A lazy row block
    was charged its full decoded upper bound plus its raw bytes and cells at insert:
    17.4 KB for an items block against 11.7 KB eagerly. The 128 MiB cache held about 7 680
    blocks instead of about 11 300, so at `lsm-reads --ops 20000` warm point reads missed in
    51 % of operations and their p50 became a miss.
    - A lazy block's charge now starts at its raw bytes and framing and grows by each value's
      heap at its first decode (`Block::charge`; a projected decode keeps and adds nothing).
      The cache records a charge per block and reconciles it on `get` (and `insert`), then
      evicts to its capacity, so a shard is within its capacity after every `get` and
      `insert`. Between reconciliations the real heap may exceed the counted bytes by what
      readers decoded after their `get`: at most a block's full value heap. The module
      documents this.
    - Rule for scans: a block a scan cursor (`RunCursor`) reads from the file is decoded at
      once and charged in full, as before the phase (`RunHandle::block_for_scan`,
      `Block::decode_eager`). A cached block is used as cached. Point and batched point reads
      keep lazy blocks. Eager decodes count in `entry_values_decoded`. A variant that also
      read eagerly any block serving two or more keys of a batched read was measured and
      dropped: clustered `multi_get` decoded about 400 values per op, and the warm key range
      barely moved.
    - `lsm-reads` reports the cache's block count after each pass, plus "100 clustered gets
      by RowId" and "multi_get of 100 clustered RowIds": 100 sorted ids within a
      1 000-RowId window. These are reported, not gated. The random-ids `multi_get` gate
      stays as specified (decision log row 6). Evidence it cannot be met: with every block
      cached the ratio is about 0.9–1.0, because each random id has its own block and the
      per-id work dominates.

35. **Item 9, measurement and close.** The post runs are `p21-post-4..6` at `0cf791e` (after
    note 34's cache fix); `p21-post-1/2` at `7b6471b` stay in `raw/` as a record. Results:
    [phase-21-results.md](../experiments/phase-21-results.md). Exit 5 is met except two rows:
    the key range of 100 reads 4.3 blocks (≤ 10, met) but its warm p50 is 0.82 × pre (gate
    0.5 ×; the row build dominates once the blocks are cached, carried to Phase 25), and
    `multi_get` of 100 random ids is 0.90 × 100 gets (gate 0.5 ×; the clustered case is 0.51 ×
    and reported). Exit 7: ops/s 3.6 × pre, commit p50 1.04 ×, Q2/Q3 0.98 ×, checkout and
    analytics p50 within 1.1 ×; cart (1.18 ×), price_stock (1.54 ×) and facet_global
    (3.96 ×) p50 miss at 3.6 × the closed-loop load, not checked at equal load. All three
    misses are kept as misses, not moved (decision log rows 6 and 14).

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review | 1 (high) The sequence step's `SchemaChanged` check and cross-check would read the `Txn`'s snapshot and miss DDL after `begin` (txn.rs:1181–1201) | They read `section.catalog` (Catalog snapshot, "Sequence step"); test `ALTER` after `begin` → `SchemaChanged` |
| spec | agent review | 2 (high) Synchronous representations are advanced densely (synchronous.rs:333–382) and their coverage needs `ts ≤ applied` (root.rs:261–284) | In scope: dense `advance` deleted, representation coverage upper is `visible_ts` (P1a, decision 10, item 4b); the 200-table test counts writer calls on indexed tables |
| spec | agent review | 3 (high) `with_faults` wrapped only reader and sink; faults in `retained_values` and the full-state checkpoint read would be lost | It wraps `gc` and `durable` too; `read_errors.rs` unchanged (item 1c) |
| spec | agent review | 4 (high) The LSM column stream holds its root and cursors for its life; batches could exceed `stream_batch_rows` | Stated: retired runs stay alive until the stream drops, bounded by the `Txn`; carry-over buffer bounds every batch (Streaming) |
| spec | agent review | 5 (med) Lazy decode in flush and compaction; cache charge unstated | Decode failure fails the job into `corruption()`, never re-encoded, no panic; compaction case in the corrupt-value test; charge = decoded upper bound + raw, guarded by warm no-regression rows |
| spec | agent review | 6 (med) Cold-table WAL test would not roll the WAL; freeze-point claim overstated | Test uses `checkpoint_flushing` and enough WAL volume; asserts flush-installed `replay_from` = drained `visible_ts`; `make_durable(freeze_ts)` noted; P7 and ADR-0024 decision 4 toned down |
| spec | agent review | 7 (med) One pre run; ops/s without tolerance; cold-latency target an estimate; facet/history targets unfounded; block bound's load-order assumption implicit | Three pre and three post runs, medians; ops/s ≥ 0.95 × pre; cold point reads gated by deterministic counters (values decoded ≤ blocks touched; blocks unchanged) plus latency ≤ 1.05 ×; facet and history reported with no-regression only; load-order assumption stated; open question removed |
| spec | agent review | 8 (low) Who builds the first snapshot and the section copy; `lsm_freeze`'s `at` | Construction after recovery builds both; `lsm_freeze` reads `visible_ts` in its drained maintenance section |
| spec | agent review | 9 (low) 29 methods, not 30; `latest` read at `coverage().upper`; recovery.rs:396 and :44/:57 missing; dropped `check_covered` asserts not replaced | Fixed counts (spec and ADR); `latest` at `applied_through`; recovery rows added to the bypass table and exit 2; `debug_assert!(read_ts <= visible_ts)` in `Txn::guarded` |
| spec | agent review | 10 (low) Non-empty `apply` assert placed in the trait split; items 1, 4, 8 too large | Assert in item 4a; items split into 1a–c, 4a–c, 8a–b |
| 1c | agent review | 1 (med) The probe regex `\.probe(\.\|\(\))` missed a rustfmt-split chain, `&t.probe`, `Arc::clone(&t.probe)` and `TableProbe::key_count(&*t.probe)` (scripts/check-disallowed.sh) | Matches `\.probe` not followed by an identifier character and the `probe` field shorthand; fixture lines for each case; `Table::with_faults`' probe move marked (note 8) |
| 1c | agent review | 2 (med-low) The awk exempted the rest of a file after its first test module (synchronous.rs:435, handover.rs:437 have mid-file test modules) | Exemption per test item up to its closing brace (brace depth), at any indentation; fixture case of engine code after a test module (note 8) |
| 1c | agent review | 3 (low) With no files found the awk read stdin | The script fails on an empty file list |
| 1a | agent review | 4 (low) `Table::coverage()` read `lower` before `applied_through` (table.rs:640) | Upper bound read first, the LSM table's old order (also in `coverage_of`) |
| 1a | agent review | 5 (note for item 5) `FaultyTable` relies on the default `scan` | Recorded as implementation note 12 for item 5 |
| 4a | agent review | 1 (medium) `freeze_at` only `debug_assert`s `applied <= at`; a caller that is not drained could freeze above a sequenced, unpublished commit, which replay would then skip (lsm.rs `freeze_at`) | Every freeze point comes from `EngineInner::drained_visible_ts(&section)`, which takes the section guard as a witness and `debug_assert`s an empty publish queue and `visible_ts == assigned_ts` (storage step, `lsm_freeze`, `checkpoint_flushing`) |
| 4a | agent review | 2 (medium) With the per-table `check_covered` gone, reads that bypass `Txn` have no upper check | `EngineInner::debug_assert_readable(ts)` (`ts <= visible_ts`) before the engine's own reads: `EngineSource` chunk reads, `latest_versions`, projection and index builds, the handover test build. The checkpoint's chunk reads are at its pin, `= C` (asserted), the `visible_ts` of its drained capture |
| 4a/4b | agent review | 3 (low) `Engine::coverage`, `index_coverage` and `projection_interval` could return an inverted `[d, d−1]` between a DDL's cell swap and its `visible_ts` | All three return `None` while the lower bound is above `visible_ts` (`RepShared::coverage` and `IndexShared::coverage` too); the coverage waits keep waiting then |
| 3/4a | agent review | 4 (low) `loom_ddl_is_atomic_for_readers` read only empty tables (trivial) | Its table 0, and every table of the two-table model, holds a row committed at 1. The models assert that it is read at every snapshot, including the untouched third table |
| 4a | agent review | 5 (low) A handle/run mismatch was caught only mid-publish | `Txn::sequence` `debug_assert`s that `Pending::tables` are exactly the record's distinct tables, in order, before the WAL append |
| 4c | agent review | 6 (low) The work-item rows of 3–4c lacked the column separator between Status and Commits | Fixed |
| 4c | agent review | 7 (low) `check_side_tables` checked keys only; no representation on the side or cold table | The side table has an index on `v` (`k mod 7`); every recovery compares the side rows (keys and values) and every index lookup with the prefix. The reference async pins were searched again (3, 18) and no assertion was dropped. The 800-loop campaign was rerun (note 23) |
| 5–8b | agent review | 1 (med) The differential ignored errors of `Txn::rows` (tests/common/mod.rs:157) | Both results are compared: equal, the same error, or every differing one `SnapshotTooOld` while a guarded read shows the pin excluded |
| 8a | agent review | 2 (med) "An LSM stream keeps its root and merge cursors" held only for `colscan`; `rows` and partial ranges built a root and cursor per chunk (lsm.rs:2382) | A local change, so done: `LsmRowScan` keeps one root and merge cursor for the read's life (note 33). The spec claim stands |
| 6 | agent review | 3 (low) `RunCursor::entry` panicked after a failed advance onto a corrupt value (run.rs:2138) | It returns `None` there; `lazy_blocks.rs` checks it after the failed move |
| 5/7 | agent review | 4 (low) The ascending-ids contract of `multi_get`/`multi_point_read` was a `debug_assert` | `assert!` at `chunked::multi_get`, `LsmAuthority::multi_get` and `multi_point_read_projected`: one pass, cheaper than sorting |
| 5 | agent review | 5 (low) `Fetched::into_rows` returned an empty `Vec` for a projected read (table.rs:235) | It panics (documented); every caller reads `Projection::Rows` |
| 8b | agent review | 6 (low) `Scan::RowFull` built every column, then picked (exec.rs:99) | `Reader::rows(t, columns)` and `Txn::rows_columns` build only `plan.needed` |
| 7 | agent review | 7 (low) No `debug_assert_readable(ts)` in the LSM `multi_get`/`rows_in` (lsm.rs:2309) | Not added: the LSM table has no engine handle, and `visible_ts` (what the check compares with) is the engine's. Every `multi_get` caller is a `Txn` read under `guarded`, which already debug-asserts `read_ts ≤ visible_ts`; the table's own `lower` is no bound for a read whose pin is being excluded |
| 9 | gateway runs p21-post-1/2 | Warm point reads 2.6–4.5× and RowId ranges 2–3.4× slower than pre; key range of 100 ≈ pre | A lazy block's charge was its full decoded upper bound plus raw bytes (1.5× eager), and warm misses rose from 16 % to 51 %. Fix: resident charge with reconciliation on `get`, and eager blocks for scan cursors (note 34) |

## Retro

- **What worked:** the narrow traits and the catalog snapshot landed without a redesign; the
  touched-only apply and the lazy entries removed the costs the architecture review named. The
  e-shop gained 3.6 × throughput, mostly from the facet query's projected batch read (73 →
  16 ms p50), which the spec had only reported, not promised.
- **What did not:** two exit 5 gates were founded on block counts and assumed blocks were the
  cost: the warm key range and random-ids `multi_get` stay CPU-bound on per-row work. Gates
  of a latency ratio need a cost model of the warm path, not only of the block reads.
- **Process:** the first post runs found a cache-charge regression no local test saw (the
  developer VM's cache is not the gateway's); measuring before closing was worth its runs. The
  closed-loop no-regression gate assumed unchanged throughput; a gain of 3.6 × made its
  per-operation rows incomparable. Later phases gate write latency at a fixed rate or compare
  runs of equal throughput.
- **Carried forward:** the row build of key ranges (Phase 25); an equal-load comparison of the
  write p50s (end-of-P2 review).
