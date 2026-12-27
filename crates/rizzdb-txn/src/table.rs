//! Transaction-engine table handle ([`Table`]), background LSM facade ([`LsmStorage`],
//! [`LsmHooks`]), staged-DDL [`EphemeralTable`], and [`ReaderSource`] adapter over
//! [`rizzdb_store::table`] (ADR-0024, ADR-0091).

use rizzdb_core::FxSet;
use std::collections::BTreeSet;
use std::sync::Arc;

use rizzdb_core::{
    Batch, ColumnId, Error, IndexDef, IndexId, Key, KeyRange, Result, Row, RowId, TableDef,
    TableId, Timestamp,
};
use rizzdb_log::Checkpointer;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::RunRef;
use rizzdb_lsm::Tree;

#[cfg(feature = "testing")]
pub use rizzdb_store::InstallHook;
#[cfg(feature = "testing")]
pub use rizzdb_store::table::SinkCalls;
pub use rizzdb_store::table::{
    ApplySink, BackfillEntries, ChunkedRead, DurableComponent, EstimateRequest, Fetched, Gc,
    IndexChunk, Projection, ReadCache, ReadChunk, RowIdRange, ScanDir, ScanRequest, TableProbe,
    TableReader, TableReaderExt, read_all, scan_chunk,
};
use rizzdb_store::{
    Applied, BulkEncoderPool, BulkLoadRuns, CheckpointTicket, CompactStep, ComponentEdit,
    ComponentFiles, FlushStep, LsmAuthority, LsmConfig, LsmStatus, MemMerge, PruneStep,
    RetainedBatch, StorageView, TableComponent,
};

use crate::clock::MonoTime;

/// A table as the transaction engine holds it: the four contract traits, the probe (behind
/// [`Table`]'s named methods), and the background storage of an LSM table (behind
/// [`Table::storage`]). All five trait objects come from the same authority (or are wrapped by
/// [`Table::with_wrapped`]).
pub(crate) struct Table {
    /// The table.
    pub id: TableId,
    /// Snapshot reads.
    pub reader: Arc<dyn TableReader>,
    /// The commit apply.
    pub sink: Arc<dyn ApplySink>,
    /// The manifest component.
    pub durable: Arc<dyn DurableComponent>,
    /// Version GC.
    pub gc: Arc<dyn Gc>,
    /// Test and measurement probes, private to this module (ADR-0024 decision 1 as amended):
    /// reached only through the named delegates of [`Table`].
    probe: Arc<dyn TableProbe>,
    /// The background storage of an LSM table (ADR-0024 decision 1 as amended), private to
    /// this module: reached only through [`Table::storage`], whose [`LsmStorage`] names the
    /// background storage calls the engine makes.
    storage: Option<LsmStorage>,
    /// The table's last-mutation timestamp: raised (`fetch_max`, Relaxed) by the publish step
    /// for each table a commit mutates and by the engine start after recovery; read by the
    /// checkpoint capture in a drained section, so exact there. A checkpoint raises a persisted
    /// representation only when its table's value is at or below the entry's `replay_from`.
    pub last_mutation: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Table")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Table {
    /// All trait objects from one implementation, and the table's background storage.
    pub fn new<T>(id: TableId, a: Arc<T>, storage: Option<Arc<LsmAuthority>>) -> Self
    where
        T: TableReader + ApplySink + DurableComponent + Gc + TableProbe + 'static,
    {
        Self {
            id,
            reader: a.clone(),
            sink: a.clone(),
            durable: a.clone(),
            gc: a.clone(),
            probe: a,
            storage: storage.map(LsmStorage),
            last_mutation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The read-fault test wrapper's table ([`Table::with_faults`]): `wrap` takes the
    /// reader, sink, durable component and GC and returns the one implementation that
    /// replaces all four; the probe (it reads no faults) and the storage are not wrapped.
    #[cfg(feature = "testing")]
    pub(crate) fn with_wrapped<W>(
        self,
        wrap: impl FnOnce(
            Arc<dyn TableReader>,
            Arc<dyn ApplySink>,
            Arc<dyn DurableComponent>,
            Arc<dyn Gc>,
        ) -> Arc<W>,
    ) -> Self
    where
        W: TableReader + ApplySink + DurableComponent + Gc + 'static,
    {
        let wrapped = wrap(self.reader, self.sink, self.durable, self.gc);
        Self {
            id: self.id,
            reader: wrapped.clone(),
            sink: wrapped.clone(),
            durable: wrapped.clone(),
            gc: wrapped,
            probe: self.probe,
            storage: self.storage,
            last_mutation: self.last_mutation,
        }
    }

    /// The table's background storage, if it is an LSM table.
    pub fn storage(&self) -> Option<&LsmStorage> {
        self.storage.as_ref()
    }

    /// [`TableProbe::version_count`] (tests and measurements).
    pub fn version_count(&self) -> usize {
        self.probe.version_count()
    }

    /// [`TableProbe::key_count`] (tests and measurements).
    pub fn key_count(&self) -> usize {
        self.probe.key_count()
    }

    /// [`TableProbe::changed_after`]: the debug cross-check against the reference authority.
    pub fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        self.probe.changed_after(id, ts)
    }

    /// [`TableProbe::key_changed_after`]: the debug cross-check against the reference authority.
    pub fn key_changed_after(&self, key: &Key, ts: Timestamp) -> Option<bool> {
        self.probe.key_changed_after(key, ts)
    }

    /// [`TableProbe::lsm`]: the LSM test and measurement hooks, LSM tables only.
    pub fn lsm(&self) -> Option<LsmHooks<'_>> {
        self.probe.lsm().map(LsmHooks)
    }

    /// [`TableProbe::sink_calls`] (tests of the touched-only apply).
    #[cfg(feature = "testing")]
    pub fn sink_calls(&self) -> Option<SinkCalls> {
        self.probe.sink_calls()
    }

    /// The timestamp of the last commit that mutated the table (0: none since the engine
    /// started, or none replayed by its recovery).
    pub fn last_mutation(&self) -> Timestamp {
        Timestamp::new(
            self.last_mutation
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Raises the last-mutation timestamp to `ts` (monotone, `fetch_max`): commits in the
    /// publish step, and the engine start after recovery (the last replayed mutation), which
    /// can never lower what a commit stored.
    pub fn note_mutation(&self, ts: Timestamp) {
        self.last_mutation
            .fetch_max(ts.get(), std::sync::atomic::Ordering::Relaxed);
    }
}

/// Adapts `&dyn Executor` to [`BulkEncoderPool`] for [`LsmAuthority::bulk_load_write`].
struct ExecutorBulkPool<'a>(&'a dyn crate::Executor);

impl BulkEncoderPool for ExecutorBulkPool<'_> {
    fn concurrent_workers(&self) -> usize {
        self.0.concurrent_workers()
    }

    fn spawn_once(&self, table: TableId, task: Box<dyn FnOnce() + Send>) {
        let mut task = Some(task);
        let _handle = self.0.spawn(
            crate::TaskName::Storage(table),
            Box::new(move || {
                if let Some(f) = task.take() {
                    f();
                }
                crate::Step::Done
            }),
        );
    }
}

/// The background storage of an LSM table, as the engine holds it ([`Table::storage`]): the
/// storage task, the stall rules, the checkpoint capture, recovery's spill, the index build's
/// backfill and the `lsm_*` wrappers. Each method forwards to the LSM table's method of the
/// same name; nothing else of the LSM table is reachable through it.
#[derive(Clone)]
pub(crate) struct LsmStorage(Arc<LsmAuthority>);

impl LsmStorage {
    /// The table.
    pub fn table(&self) -> TableId {
        self.0.table()
    }

    /// Begins building direct sorted L0 runs for a chunked commit (`ADR-0081`).
    pub(crate) fn begin_chunked_l0(
        &self,
        commit_ts: Timestamp,
        stage_only: bool,
    ) -> rizzdb_store::ChunkedL0Builder {
        self.0.begin_chunked_l0(commit_ts, stage_only)
    }

    /// The table's LSM configuration.
    pub fn config(&self) -> &LsmConfig {
        self.0.config()
    }

    /// The table's trees in list order.
    pub fn trees(&self) -> Vec<Tree> {
        self.0.trees()
    }

    /// The table's trees ordered by L0 compaction pressure (`ADR-0014`).
    pub fn compaction_trees(&self) -> Vec<Tree> {
        self.0.compaction_trees()
    }

    /// Level-0 runs of `tree` in the published root.
    pub fn level0_runs(&self, tree: Tree) -> usize {
        self.0.level0_runs(tree)
    }

    /// What the storage rules read from the published root.
    pub fn storage_view(&self) -> StorageView {
        self.0.storage_view()
    }

    /// Takes the table's new-storage-work mark (a freeze or an install since the storage task's
    /// last step).
    pub fn take_news(&self) -> bool {
        self.0.take_storage_news()
    }

    /// Allows durable flush installs (after recovery's re-persist).
    pub fn start_storage(&self) {
        self.0.start_storage();
    }

    /// Whether durable flush installs are allowed.
    pub fn storage_started(&self) -> bool {
        self.0.storage_started()
    }

    /// Marks the table's storage task dead (a panicking step).
    pub fn mark_task_dead(&self) {
        self.0.mark_task_dead();
    }

    /// Whether the table's storage task panicked.
    pub fn task_dead(&self) -> bool {
        self.0.task_dead()
    }

    /// Freezes the active memtable at `at` if it is non-empty; returns whether it froze.
    pub fn freeze_at(&self, at: Timestamp) -> bool {
        self.0.freeze_at(at)
    }

    /// The idle marks of an explicit checkpoint.
    pub fn mark_explicit_idle(&self) {
        self.0.mark_explicit_idle();
    }

    /// One flush step.
    ///
    /// # Errors
    ///
    /// As the LSM table's `flush_step`.
    pub fn flush_step(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        task: bool,
    ) -> Result<FlushStep> {
        self.0.flush_step(manifest, task)
    }

    /// Flushes the oldest frozen memtable to completion; returns whether there was one.
    ///
    /// # Errors
    ///
    /// As the LSM table's `flush_oldest`.
    pub fn flush_oldest(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.flush_oldest(manifest)
    }

    /// When the failed flush may be retried.
    pub fn flush_retry_at(&self) -> Option<MonoTime> {
        self.0.flush_retry_at()
    }

    /// Non-blocking read of [`Self::flush_retry_at`] (`None` while a flush is actively running).
    pub fn try_flush_retry_at(&self) -> Option<MonoTime> {
        self.0.try_flush_retry_at()
    }

    /// Recovery's spill of the frozen memtables, if `allowed`.
    ///
    /// # Errors
    ///
    /// As the LSM table's `spill`.
    pub fn spill(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<()> {
        self.0.spill(manifest, allowed)
    }

    /// The memtable merge computed from the published root.
    pub fn memtable_merge(&self) -> Option<MemMerge> {
        self.0.memtable_merge()
    }

    /// Installs `merged`; returns whether it was installed.
    pub fn install_memtable_merge(&self, merged: MemMerge) -> bool {
        self.0.install_memtable_merge(merged)
    }

    /// One compaction step of `tree`.
    ///
    /// # Errors
    ///
    /// As the LSM table's `compact_step`.
    pub fn compact_step(
        &self,
        tree: Tree,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        task: bool,
    ) -> Result<CompactStep> {
        self.0.compact_step(tree, manifest, task)
    }

    /// When the failed compaction of `tree` may be retried.
    pub fn compaction_retry_at(&self, tree: Tree) -> Option<MonoTime> {
        self.0.compaction_retry_at(tree)
    }

    /// Non-blocking read of [`Self::compaction_retry_at`] (`None` while `tree` is compacting).
    pub fn try_compaction_retry_at(&self, tree: Tree) -> Option<MonoTime> {
        self.0.try_compaction_retry_at(tree)
    }

    /// Whether `tree` has a compaction job in memory (test hooks).
    #[cfg(feature = "testing")]
    pub fn compaction_in_progress(&self, tree: Tree) -> bool {
        self.0.compaction_in_progress(tree)
    }

    /// Runs `tree`'s compaction job in memory, if any, to its install (the close).
    ///
    /// # Errors
    ///
    /// As the LSM table's `finish_compaction_job`.
    pub fn finish_compaction_job(
        &self,
        tree: Tree,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<()> {
        self.0.finish_compaction_job(tree, manifest)
    }

    /// Rewrites every run of the row tree once.
    ///
    /// # Errors
    ///
    /// As the LSM table's `compact_all`.
    pub fn compact_all(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<()> {
        self.0.compact_all(manifest)
    }

    /// The first corruption a read of the table found.
    pub fn corruption(&self) -> Option<Error> {
        self.0.corruption()
    }

    /// Retires `ids` (an index build's runs).
    pub fn retire_files(&self, ids: &[FileId]) {
        self.0.retire_files(ids);
    }

    /// Number of ordered-index trees currently attached to this table.
    pub fn index_tree_count(&self) -> usize {
        self.0.index_tree_count()
    }

    /// The upper bound of the bytes of `index`'s tree.
    pub fn index_upper_bytes(&self, index: IndexId) -> Option<u64> {
        self.0.index_upper_bytes(index)
    }

    /// Writes a backfill's entries to runs of `index`'s tree.
    ///
    /// # Errors
    ///
    /// As the LSM table's `backfill_write`.
    pub fn backfill_write(
        &self,
        index: IndexId,
        t0: Timestamp,
        entries: &mut dyn Iterator<Item = Result<(Box<[u8]>, u64)>>,
        split: bool,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        files: &mut Vec<FileId>,
    ) -> Result<Vec<RunRef>> {
        self.0
            .backfill_write(index, t0, entries, split, manifest, files)
    }

    /// Writes sorted arena-backed backfill entries into ordered-index runs without per-row heap
    /// allocations.
    #[allow(clippy::too_many_arguments)]
    pub fn backfill_write_arena(
        &self,
        index: IndexId,
        t0: Timestamp,
        bytes: &[u8],
        entries: &[(u32, u32, u64)],
        split: bool,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        files: &mut Vec<FileId>,
    ) -> Result<Vec<RunRef>> {
        self.0
            .backfill_write_arena(index, t0, bytes, entries, split, manifest, files)
    }

    /// Merges a backfill's spilled runs.
    ///
    /// # Errors
    ///
    /// As the LSM table's `backfill_merge`.
    pub fn backfill_merge(&self, index: IndexId, spills: &[RunRef]) -> Result<BackfillEntries> {
        self.0.backfill_merge(index, spills)
    }

    /// Installs a backfill's runs as `index`'s tree.
    ///
    /// # Errors
    ///
    /// As the LSM table's `install_backfill`.
    pub fn install_backfill(
        &self,
        index: IndexId,
        t0: Timestamp,
        runs: &[RunRef],
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.install_backfill(index, t0, runs, manifest)
    }

    /// Whether this table can accept direct-run bulk ingestion.
    pub(crate) fn can_bulk_load(&self) -> bool {
        self.0.can_bulk_load()
    }

    /// Returns clean non-overlapping format-2 runs covering `slots` at `ts` when eligible for
    /// direct shredded/dictionary bulk index builds (`ADR-0049`).
    pub(crate) fn clean_column_runs_at(
        &self,
        ts: Timestamp,
        slots: &[usize],
    ) -> Option<Vec<std::sync::Arc<rizzdb_lsm::RunHandle>>> {
        self.0.clean_column_runs_at(ts, slots)
    }

    /// Streams `rows` into sorted deep-level `Tree::Rows` and primary-key `Tree::Index` runs at `load_ts`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bulk_load_write(
        &self,
        def: &TableDef,
        load_ts: Timestamp,
        rows: impl IntoIterator<Item = Result<Row>>,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        retire_queue: &rizzdb_log::checkpoint::RetireQueue,
        executor: Option<&dyn crate::Executor>,
        max_key_buf_bytes: Option<usize>,
        inline_value_threshold: usize,
        cancel: Option<&dyn Fn() -> Result<()>>,
        files: &mut Vec<FileId>,
        spill_files: &mut Vec<FileId>,
        blob_files: &mut Vec<FileId>,
    ) -> Result<BulkLoadRuns> {
        let pool = executor.map(ExecutorBulkPool);
        let pool_ref = pool.as_ref().map(|p| p as &dyn BulkEncoderPool);
        self.0.bulk_load_write(
            def,
            load_ts,
            rows,
            manifest,
            retire_queue,
            pool_ref,
            max_key_buf_bytes,
            inline_value_threshold,
            cancel,
            files,
            spill_files,
            blob_files,
        )
    }

    /// Opens bulk-loaded runs into a `Version` and [`rizzdb_log::manifest::LsmEntry`].
    pub(crate) fn open_bulk_runs(
        &self,
        load_ts: Timestamp,
        built: &BulkLoadRuns,
    ) -> Result<(rizzdb_log::manifest::LsmEntry, rizzdb_lsm::Version)> {
        self.0.open_bulk_runs(load_ts, built)
    }

    /// Atomically reserves row sequences `0..count` for a direct-run bulk load if untouched.
    pub(crate) fn try_claim_bulk_sequence(&self, count: u64) -> bool {
        self.0.try_claim_bulk_sequence(count)
    }

    /// Publishes an installed bulk load into the live LSM authority.
    pub(crate) fn install_bulk_load(
        &self,
        entry: rizzdb_log::manifest::LsmEntry,
        version: rizzdb_lsm::Version,
        load_ts: Timestamp,
        wal_now: u64,
    ) {
        self.0.install_bulk_load(entry, version, load_ts, wal_now);
    }
}

/// The LSM test and measurement hooks of a table ([`Table::lsm`]), as the engine's
/// `lsm_*` wrappers call them. Each method forwards to the LSM table's method of the same
/// name; nothing else of the LSM table is reachable through it.
#[derive(Clone, Copy)]
pub(crate) struct LsmHooks<'a>(&'a LsmAuthority);

impl LsmHooks<'_> {
    /// The table's trees in list order.
    pub fn trees(&self) -> Vec<Tree> {
        self.0.trees()
    }

    /// Flushes the oldest frozen memtable to completion; returns whether there was one.
    ///
    /// # Errors
    ///
    /// As the LSM table's `flush_oldest`.
    pub fn flush_oldest(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.flush_oldest(manifest)
    }

    /// Runs one compaction of `tree` to completion; returns whether one was installed.
    ///
    /// # Errors
    ///
    /// As the LSM table's `compact`.
    pub fn compact(
        &self,
        tree: Tree,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.compact(tree, manifest)
    }

    /// Compacts level 0 of `tree` into level 1.
    ///
    /// # Errors
    ///
    /// As the LSM table's `compact_level0`.
    pub fn compact_level0(
        &self,
        tree: Tree,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.compact_level0(tree, manifest)
    }

    /// The group-size histogram of the row tree.
    ///
    /// # Errors
    ///
    /// As the LSM table's `group_histogram`.
    pub fn group_histogram(&self) -> Result<Vec<u64>> {
        self.0.group_histogram()
    }

    /// The row tree's runs in the published root, level 0 first.
    pub fn row_runs(&self) -> Vec<Arc<rizzdb_lsm::RunHandle>> {
        self.0.row_runs()
    }

    /// The table's LSM counters.
    pub fn status(&self) -> LsmStatus {
        self.0.status()
    }

    /// The run files the published root names.
    pub fn run_ids(&self) -> BTreeSet<FileId> {
        self.0.run_ids()
    }

    /// Sets the hook run inside `installed` between the `Version` build and the root swap.
    #[cfg(feature = "testing")]
    pub fn set_install_hook(&self, hook: Option<InstallHook>) {
        self.0.set_install_hook(hook);
    }

    /// Sets the hook run by every flush after its job finished.
    #[cfg(feature = "testing")]
    pub fn set_flush_hook(&self, hook: Option<InstallHook>) {
        self.0.set_flush_hook(hook);
    }
}

/// Always-empty ephemeral authority for uncommitted staged DDL tables (`CREATE TABLE` /
/// `TRUNCATE TABLE` inside a multi-statement transaction before commit, `ADR-0060`).
///
/// The transaction's own write-set overlay holds every staged row; this authority only
/// allocates monotonic `RowId` sequences and answers empty reads for the table and its
/// attached ordered indexes until commit installs the real durable authority.
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
pub(crate) struct EphemeralTable {
    lower: Timestamp,
    next_sequence: std::sync::atomic::AtomicU64,
    // lock: leaf (staged DDL ordered-index set)
    indexes: rizzdb_sync::sync::EngineMutex<BTreeSet<IndexId>>,
}

impl EphemeralTable {
    /// Creates an empty ephemeral authority for `def` starting at `created_at`.
    pub(crate) fn new(def: &TableDef, created_at: Timestamp) -> Self {
        let mut indexes = BTreeSet::new();
        if let Some(pk) = def.primary_key_index {
            indexes.insert(pk);
        }
        Self {
            lower: created_at,
            next_sequence: std::sync::atomic::AtomicU64::new(0),
            indexes: rizzdb_sync::sync::EngineMutex::new(indexes),
        }
    }

    fn has_index(&self, index: IndexId) -> bool {
        rizzdb_sync::sync::engine_lock(&self.indexes).contains(&index)
    }
}

// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
struct EmptyRead {
    columns: Option<Vec<rizzdb_core::DataType>>,
}

impl ChunkedRead for EmptyRead {
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk> {
        rizzdb_store::chunked::check_chunk_max(max)?;
        let fetched = match &self.columns {
            None => Fetched::Rows(Vec::new()),
            Some(types) => Fetched::Columns(Batch {
                row_ids: Vec::new(),
                columns: types
                    .iter()
                    .map(|t| rizzdb_core::Column::empty(*t))
                    .collect(),
            }),
        };
        Ok(ReadChunk {
            fetched,
            examined_through: None,
            examined_key: None,
            more: false,
        })
    }
}

fn empty_read_for(
    projection: Projection<'_>,
    json_projs: &[rizzdb_core::JsonPathProj],
) -> EmptyRead {
    match projection {
        Projection::Rows | Projection::FilteredRows { .. } => EmptyRead { columns: None },
        Projection::Columns { def, columns } => {
            let mut types: Vec<rizzdb_core::DataType> = columns
                .iter()
                .map(|c| def.columns[c.index()].data_type)
                .collect();
            types.extend(json_projs.iter().map(|p| p.target_type));
            EmptyRead {
                columns: Some(types),
            }
        }
    }
}

impl TableReader for EphemeralTable {
    fn lower(&self) -> Timestamp {
        self.lower
    }

    fn get(&self, _ts: Timestamp, _id: RowId) -> Result<Option<Row>> {
        Ok(None)
    }

    fn multi_get(
        &self,
        _ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
        _cache: ReadCache,
        _res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Fetched> {
        assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "multi_get ids strictly ascending"
        );
        rizzdb_store::chunked::check_read(projection, &[])?;
        Ok(match projection {
            Projection::Rows | Projection::FilteredRows { .. } => Fetched::Rows(Vec::new()),
            Projection::Columns { def, columns } => Fetched::Columns(Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            }),
        })
    }

    fn scan<'a>(
        &'a self,
        _ts: Timestamp,
        req: ScanRequest<'a>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        rizzdb_store::chunked::check_read(req.projection, req.filter)?;
        if !req.text_filters.is_empty()
            || !req.json_filters.is_empty()
            || !req.json_projs.is_empty()
        {
            let Projection::Columns { def, .. } = req.projection else {
                return Err(Error::Unsupported {
                    message: "a filtered read of whole rows (the filter needs a projection's \
                              definition)"
                        .to_owned(),
                });
            };
            rizzdb_store::chunked::validate_text_filters(def, req.text_filters)?;
            rizzdb_store::chunked::validate_json_pushdown(def, req.json_filters, req.json_projs)?;
        }
        Ok(Box::new(empty_read_for(req.projection, req.json_projs)))
    }

    fn index_get(
        &self,
        _ts: Timestamp,
        index: IndexId,
        _prefix: &Key,
        _slots: Option<&[usize]>,
    ) -> Result<Option<(RowId, Row)>> {
        if !self.has_index(index) {
            return Err(Error::UnknownIndex { index });
        }
        Ok(None)
    }

    fn index_probes(
        &self,
        _ts: Timestamp,
        index: IndexId,
        prefixes: &[Key],
        out: &mut [Option<RowId>],
    ) -> Result<()> {
        debug_assert_eq!(out.len(), prefixes.len());
        if !self.has_index(index) {
            return Err(Error::UnknownIndex { index });
        }
        out.fill(None);
        Ok(())
    }

    fn index_entries(
        &self,
        _ts: Timestamp,
        index: IndexId,
        _range: &KeyRange,
        _resume: Option<&Key>,
        _dir: ScanDir,
        _max: usize,
    ) -> Result<IndexChunk> {
        if !self.has_index(index) {
            return Err(Error::UnknownIndex { index });
        }
        Ok(IndexChunk::default())
    }

    fn index_range<'a>(
        &'a self,
        _ts: Timestamp,
        index: IndexId,
        _range: &'a KeyRange,
        projection: Projection<'a>,
        _res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        if !self.has_index(index) {
            return Err(Error::UnknownIndex { index });
        }
        rizzdb_store::chunked::check_read(projection, &[])?;
        Ok(Box::new(empty_read_for(projection, &[])))
    }

    fn estimate(&self, req: EstimateRequest<'_>) -> Option<u64> {
        match req {
            EstimateRequest::RunRows | EstimateRequest::MemtableRows => Some(0),
            EstimateRequest::IndexEntries { index, .. } => self.has_index(index).then_some(0),
        }
    }
}

impl ApplySink for EphemeralTable {
    fn allocate_sequence(&self) -> u64 {
        self.next_sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn apply(&self, _commit_ts: Timestamp, _mutations: &[Applied<'_>]) {}

    fn applied_through(&self) -> Timestamp {
        self.lower
    }

    fn supports_updates(&self) -> bool {
        true
    }

    fn sequence_allocated(&self) -> bool {
        self.next_sequence
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
    }

    fn supports_ordered_indexes(&self) -> bool {
        true
    }

    fn index_added(&self, def: &IndexDef, _table: &TableDef, _ts: Timestamp) -> Result<()> {
        rizzdb_sync::sync::engine_lock(&self.indexes).insert(def.id);
        Ok(())
    }

    fn index_dropped(&self, index: IndexId, _ts: Timestamp) {
        rizzdb_sync::sync::engine_lock(&self.indexes).remove(&index);
    }
}

impl DurableComponent for EphemeralTable {
    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
        CheckpointTicket {
            ts,
            next_sequence,
            dirty: false,
            token: 0,
            keeps_wal: false,
        }
    }

    fn write_checkpoint(
        &self,
        _ticket: &CheckpointTicket,
        _pin_ts: Timestamp,
        _files: &mut ComponentFiles<'_>,
    ) -> Result<ComponentEdit> {
        Err(Error::Unsupported {
            message: "ephemeral staged table cannot be checkpointed".to_owned(),
        })
    }

    fn installed(&self, _entry: &TableComponent) {}

    fn component(&self) -> Option<TableComponent> {
        None
    }

    fn needs_write(&self) -> bool {
        false
    }

    fn end_replay_at(&self, _visible_ts: Timestamp, _prune_horizon: Timestamp) {}
}

impl Gc for EphemeralTable {
    fn prune(&self, _horizon: Timestamp, _max: usize) -> PruneStep {
        PruneStep {
            more: false,
            stats: Default::default(),
        }
    }

    fn live_bytes(&self) -> u64 {
        0
    }

    fn retained_bytes(&self, _version: Timestamp, _conflict: Timestamp) -> u64 {
        0
    }

    fn retained_values(
        &self,
        _horizon: Timestamp,
        _column: ColumnId,
        _default: &rizzdb_core::Value,
        _rows: &[RowId],
        _max: usize,
    ) -> Result<RetainedBatch> {
        Ok(RetainedBatch::default())
    }

    fn collect_live_blob_ids(&self, _out: &mut FxSet<FileId>) {}
}

impl TableProbe for EphemeralTable {
    fn version_count(&self) -> usize {
        0
    }

    fn key_count(&self) -> usize {
        0
    }
}

/// Adapts `Arc<dyn TableReader>` to [`rizzdb_index::source::RowSource`] (orphan-rule bridge since
/// `TableReader` lives in `rizzdb-store` and `RowSource` lives in `rizzdb-index`).
pub(crate) struct ReaderSource(
    pub(crate) Arc<dyn TableReader>,
    pub(crate) rizzdb_core::ctx::SharedResources,
);

impl rizzdb_index::source::RowSource for ReaderSource {
    type Chunks<'a>
        = ReaderRows<'a>
    where
        Self: 'a;

    type BatchChunks<'a>
        = ReaderBatches<'a>
    where
        Self: 'a;

    fn row(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
        self.0.get(ts, id)
    }

    fn rows(&self, ts: Timestamp) -> Result<ReaderRows<'_>> {
        Ok(ReaderRows(self.0.scan(
            ts,
            ScanRequest::rows(RowIdRange::all()).with_resources(self.1.clone()),
        )?))
    }

    fn rows_projected<'a>(
        &'a self,
        ts: Timestamp,
        def: &'a TableDef,
        columns: &'a [ColumnId],
    ) -> Result<ReaderBatches<'a>> {
        Ok(ReaderBatches(
            self.0.scan(
                ts,
                ScanRequest::columns(RowIdRange::all(), def, columns, &[])
                    .with_resources(self.1.clone()),
            )?,
        ))
    }

    fn columns(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        def: &TableDef,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        Ok(self
            .0
            .multi_get(
                ts,
                ids,
                Projection::Columns { def, columns },
                ReadCache::Fill,
                Some(&self.1),
            )?
            .into_batch()
            .expect("a projected read"))
    }
}

/// The reader's full row scan as [`rizzdb_index::source::RowChunks`].
pub struct ReaderRows<'a>(Box<dyn ChunkedRead + 'a>);

impl rizzdb_index::source::RowChunks for ReaderRows<'_> {
    fn next_rows(&mut self, max: usize) -> Result<rizzdb_index::source::RowChunk> {
        let chunk = self.0.next_chunk(max)?;
        Ok(rizzdb_index::source::RowChunk {
            rows: chunk.fetched.into_rows(),
            more: chunk.more,
        })
    }
}

/// The reader's projected column scan as [`rizzdb_index::source::BatchChunks`].
pub struct ReaderBatches<'a>(Box<dyn ChunkedRead + 'a>);

impl rizzdb_index::source::BatchChunks for ReaderBatches<'_> {
    fn next_batch(&mut self, max: usize) -> Result<rizzdb_index::source::BatchChunk> {
        let chunk = self.0.next_chunk(max)?;
        Ok(rizzdb_index::source::BatchChunk {
            batch: chunk
                .fetched
                .into_batch()
                .expect("a projected read gives a batch"),
            more: chunk.more,
        })
    }
}
