//! Transactions for RizzDB (ADR-0003, ADR-0005, ADR-0006, ADR-0013, ADR-0024): the per-table authorities behind
//! the [`TableReader`], [`ApplySink`], [`DurableComponent`] and [`Gc`] traits, the serialized
//! commit section on top of the durable layer, snapshot pins and version GC.
//!
//! Lock order: storage gate (rank 0) → checkpoint-run mutex → GC mutex → maintenance mutexes →
//! bulk gate → commit mutex → manifest mutex → authority lock → root cells → leaves (registry,
//! subscription queues, index builds, row locks), as ranks checked in debug builds
//! ([`locks::rank`]); the manifest mutex is never taken with a commit, store or authority lock
//! held. An authority lock is never held together with an index lock; the pin keeps `read_ts`
//! readable.
//!
//! ## State Machines and Gates
//!
//! 1. **Engine lifecycle & storage gate (`crate::close::CloseState`):** `Open -> Poisoned | Closed`
//!    (`poisoned` + `closed` flags + re-entrant per-thread `RwLock` barrier at rank 0). Guards
//!    every storage/help/checkpoint/maintenance entry point and prevents WAL appends after poison
//!    or close (`ADR-0039`).
//! 2. **Commit fence & bulk gate (`crate::commit_fence::CommitFence`, `CommitPipeline::bulk_gate`):**
//!    Shared `bulk_gate` (rank 4) for normal/DDL commits (`CommitSection`, rank 5); exclusive
//!    `bulk_gate` + drained section for direct manifest installs (`bulk_load`, `ADR-0051`).
//! 3. **Group-commit pipeline (`crate::pipeline::LeaderState` + `CommitPipeline`):**
//!    `assigned_ts` → durability leader `fsync` (`durable_ts`) → flat-combining publish
//!    (`visible_ts`, `ADR-0023`).
//! 4. **Catalog & index lifecycle (`crate::catalog::Lifecycle`, `RootCell<CatalogSnapshot>`):**
//!    `Created -> Ready | Failed | Dropped` published atomically on `CommitSection` (`ADR-0060`).
//! 5. **Ordered-index online builds (`IndexBuilds`, `crate::build::Phase`):**
//!    Single leaf-locked map `IndexId -> Active(BuildJob) | Failed(Error)` tracking
//!    `Start -> Backfill -> MergeSpills -> CatchUp -> Install -> Ready` (`ADR-0030`).
//! 6. **Derived index segment stores (`BitmapSegmentStore`, `JsonBitmapStore`, `FtsStore`):**
//!    Manifest-registered base + delta `.seg` files and bounded signed deltas (`ADR-0083`).
//! 8. **LSM table memtable & flush (`crate::lsm::memtable`, `crate::lsm::flush`):**
//!    `Active -> Frozen -> Flushing -> Installed` coordinated with `Manifest` (rank 6) and
//!    `SnapshotRegistry` horizons.
//! 9. **Row lock table (`crate::lock_table::RowLockTable`):**
//!    Sharded multi-granularity lock table (`IS`/`IX`/`S`/`X` table locks and `Shared`/`Exclusive`
//!    row locks) with FIFO waiters, on-demand live deadlock DFS, timeout/cancel wakeup, and
//!    upgrade-safe cancellation (`ADR-0082`).
//! 10. **Background settle tracker (`crate::settle::SettleState`):**
//!     Tracks maintenance task convergence for `Engine::settle`.

mod accessors;
pub mod anatomy;
pub use rizzdb_store::authority;
mod backup;
mod batch_stream;
mod bitmap_segments;
pub(crate) mod blobs;
mod build;
mod bulk_load;
mod catalog;
mod seg_store;
pub(crate) use rizzdb_store::checked_vfs;
mod checkpoint_capture;
pub(crate) use rizzdb_store::chunked;
pub mod clock;
mod close;
mod commit_fence;
mod config;
mod conflict;
mod ddl;
mod events;
mod executor;
mod facets;
pub use facets::Prefilter;
pub mod fts;
mod index;
pub mod json_bitmap;
pub(crate) mod lock_table;
pub mod locks;
#[cfg(all(test, loom))]
mod loom_read_guard;
pub(crate) use rizzdb_store::lsm;
mod lsm_control;
#[cfg(all(test, loom))]
mod lsm_publish_loom;
mod maintenance;
mod open;
mod ordered;
mod pipeline;
mod recovery;
#[cfg(feature = "testing")]
pub(crate) use rizzdb_store::reference;
pub mod registry;
pub mod repr;
mod retention;
mod row_cursor;
mod settle;
#[cfg(all(test, shuttle, not(loom)))]
mod shuttle_tests;
#[cfg(all(test, shuttle, not(loom)))]
mod sim_history_tests;
mod stats;
mod storage;
mod table;
#[cfg(feature = "testing")]
pub mod testing;
mod txn;
mod verify;

type ConsumerBatch = (rizzdb_log::Record, Vec<Option<rizzdb_core::Row>>);

#[cfg(feature = "testing")]
pub(crate) use accessors::EngineSource;
pub use accessors::{RepresentationBytes, Session};
#[cfg(feature = "testing")]
pub use backup::{BackupHook, BackupPoint};
pub use backup::{BackupOptions, BackupReport};
pub use batch_stream::BatchStream;
pub use build::IndexBuildState;
pub use bulk_load::{BulkLoadMode, BulkLoadPath, BulkLoadReport};
pub use catalog::{GcStats, PruneStep};
#[cfg(feature = "testing")]
pub(crate) use checkpoint_capture::CaptureProbeCell;
#[cfg(feature = "testing")]
pub use checkpoint_capture::{CaptureProbe, CheckpointHook};
pub(crate) use checkpoint_capture::{
    CapturedTable, CheckpointCapture, write_and_install_with_bitmaps,
};
pub use clock::{Clock, MonoTime, SimClock, SystemClock};
#[cfg(feature = "testing")]
pub use config::TestHooks;
pub use config::{
    EngineConfig, Maintenance, PinPolicy, RetentionBudget, ScrubConfig, WalPreallocation,
};
pub use events::{BackgroundError, Event, EventSink, StderrSink};
#[cfg(feature = "testing")]
pub use executor::SeededExecutor;
pub use executor::{DEFAULT_TICK, Executor, PoolStats, Step, TaskHandle, TaskName, WorkerPool};
#[cfg(all(shuttle, not(loom), feature = "testing"))]
pub use executor::{SimConfig, SimExecutor, SimNetwork, SimNodeId, SimPacket, SimReport, SimTime};
pub use fts::{FtsHits, FtsStats};
pub use index::IndexStats;
pub use json_bitmap::{JsonBitmapPred, JsonFacetResult};
pub use locks::{LockClass, LockStatsSnapshot};
pub use lsm::{LSM_TINY_VAR, LsmConfig, LsmStatus, RowStorage, STORAGE_VAR, lsm_tiny};
pub use ordered::{IndexEntries, ordered_entries_unrecorded, thread_ordered_entries_asked};
pub use pipeline::Durability;
pub use registry::{
    Horizons, MaintenancePurpose, PinAge, PinAges, PinKind, Revocation, SnapshotPin,
    SnapshotRegistry,
};
pub use repr::RepId;
pub(crate) use retention::RetentionCounters;
pub use retention::RetentionStats;
pub use rizzdb_index::RoaringBitmap;
pub use rizzdb_index::facets::{
    BitmapScan, Estimate, FacetCounts, FacetRequest, FacetSelect, IndexColumn,
};
pub use rizzdb_index::fts::tokenize as fts_tokenize;
pub use rizzdb_index::ordered::IndexKeep;
pub use rizzdb_index::pbitmap::Candidates;
/// The lifecycle of a derived index: alias for [`Lifecycle`].
pub use rizzdb_index::rep::Lifecycle as SyncLifecycle;
pub use rizzdb_index::rep::{Lifecycle, SyncStats};
pub use rizzdb_index::segment::json_bitmap::JsonBitmapStats;
pub use rizzdb_lsm::scan_stats::{ScanStats, capture_scan_stats};
pub use rizzdb_sync::locks::WaitHistogram;
pub use rizzdb_sync::stream::{Published, Subscription};
pub use row_cursor::RowCursor;
pub use stats::{BlockCacheMetrics, EngineMetrics, IndexMetrics, ScrubMetrics};
pub use storage::LsmStats;
#[cfg(feature = "testing")]
pub use table::SinkCalls;
pub(crate) use table::Table;
pub use table::{
    ApplySink, ChunkedRead, DurableComponent, EstimateRequest, Fetched, Gc, Projection, ReadCache,
    ReadChunk, RowIdRange, ScanDir, ScanRequest, TableProbe, TableReader, TableReaderExt,
};
pub use txn::spill::{IdSpillBuffer, OwnedSpillReader, RowSpillBuffer, SpillFile, SpillReader};
pub use txn::{
    CommitTrace, OwnedTxn, ProjectedRow, ReadTxn, ResolvedCatalogObject, SequenceAccessor,
    StatementGuard, Txn, TxnKind, TxnSavepoint,
};
pub use verify::{ScrubReport, VerifyFinding, VerifyFindingKind, VerifyOptions, VerifyReport};

use rizzdb_core::{Result, TableId, Timestamp};
use rizzdb_log::{CatalogHistory, Checkpointer, Durable, Record, RecoveryReport, Vfs};
pub use rizzdb_log::{InvalidRecordPolicy, Truncation};

/// Whether this build has the `testing` feature: test hooks, probes, oracles and the columnar
/// test authority are compiled in, and the environment switches [`STORAGE_VAR`] and
/// [`LSM_TINY_VAR`] are read. A measurement reports it (`testing: on|off`).
pub const BUILT_WITH_TESTING: bool = cfg!(feature = "testing");

use crate::catalog::CatalogSnapshot;
use rizzdb_sync::sync::{Arc, AtomicBool, AtomicU64, Ordering};

// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
pub(crate) struct CommitSection {
    /// The WAL writer and the row-free meta state (no row mirror).
    pub durable: Durable,
    /// The recent-change table commit validation reads (ADR-0017); empty after recovery.
    pub conflicts: conflict::ConflictTable,
    /// Commit-stream subscriptions; pushed to inside the commit section (ADR-0003).
    pub subscriptions: Vec<std::sync::Arc<Subscription>>,
    /// The catalog history: extended by every DDL commit after its WAL write (`Arc::make_mut`);
    /// a checkpoint's capture clones the `Arc`. A DDL commit while a checkpoint still holds the
    /// captured `Arc` deep-copies the history inside the commit section: O(DDL records),
    /// bounded by the catalog's size, not by rows (an append-only shared form is a possible
    /// optimization if DDL volume grows). Otherwise the push is in place.
    pub history: std::sync::Arc<CatalogHistory>,
    /// The publish queue (ADR-0023 decision 2): commits sequenced (appended, keys recorded,
    /// `assigned_ts` advanced) and not yet published, in `commit_ts` order. Whoever holds the
    /// section publishes its publishable head (flat combining); a draining acquisition
    /// publishes all of it.
    pub queue: std::collections::VecDeque<pipeline::Pending>,
    /// The section's copy of the catalog snapshot: equal to the engine's cell; replaced by DDL
    /// before the cell. The publish step and the sequence step's schema check read it, never
    /// the transaction's own snapshot.
    pub catalog: Arc<CatalogSnapshot>,
    /// Existing tables with in-flight staged or FK-referenced `CREATE UNIQUE INDEX` backfills
    /// after WAL commit (`ADR-0060`): concurrent writers to these tables receive `SchemaChanged`
    /// until every tracked index reaches `IndexReady` or is dropped/failed, so no duplicate can
    /// race `Phase::Flag` (including across crash recovery or when background workers are 0).
    pub staged_unique_building:
        std::collections::HashMap<TableId, std::collections::HashSet<rizzdb_core::IndexId>>,
}

impl CommitSection {
    /// Adds a durably committed catalog record to the history (in place, or after one copy if a
    /// checkpoint's capture still shares it).
    fn push_history(&mut self, record: &Record) {
        if let Record::Catalog(c) = record {
            std::sync::Arc::make_mut(&mut self.history)
                .push(c)
                .expect("engine bug: a validated DDL record does not extend the history");
        }
    }

    /// Fences concurrent DML writers to `table` until unique index `index` finishes building.
    pub(crate) fn fence_unique_build(&mut self, table: TableId, index: rizzdb_core::IndexId) {
        self.staged_unique_building
            .entry(table)
            .or_default()
            .insert(index);
    }

    /// Releases the unique-build fence for `index` on `table` (when it becomes ready, fails, or is
    /// dropped).
    pub(crate) fn unfence_unique_build(&mut self, table: TableId, index: rizzdb_core::IndexId) {
        if let std::collections::hash_map::Entry::Occupied(mut e) =
            self.staged_unique_building.entry(table)
        {
            e.get_mut().remove(&index);
            if e.get().is_empty() {
                e.remove();
            }
        }
    }

    /// Releases all unique-build fences for `table` (when the table is dropped or truncated).
    pub(crate) fn unfence_table_unique_builds(&mut self, table: TableId) {
        self.staged_unique_building.remove(&table);
    }
}

impl CommitSection {
    /// Pushes a published record to every subscription; a full queue disconnects it.
    pub fn publish(&mut self, record: &Record, images: &[Option<rizzdb_core::Row>]) {
        rizzdb_sync::stream::publish_to(&mut self.subscriptions, record, images);
    }
}

/// Sets the engine's poisoned flag if dropped while unwinding: wraps the authority apply and
/// the publication (ADR-0016: only an authority failure poisons; the std commit mutex is
/// poisoned by the same unwind).
pub(crate) struct PoisonOnUnwind<'a>(pub &'a AtomicBool);

impl Drop for PoisonOnUnwind<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::Release);
        }
    }
}

/// The commit-section guard: the timed commit mutex guard plus the thread's in-section flag
/// (released in that order); then the roots and writers retired during the section are
/// dropped, outside the commit mutex (`SyncReps::retired`).
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
pub(crate) struct CommitGuard<'a> {
    /// Always `Some` until dropped.
    timed: Option<
        rizzdb_sync::locks::Timed<'a, rizzdb_sync::sync::EngineMutexGuard<'a, CommitSection>>,
    >,
    flag: Option<rizzdb_sync::locks::SectionGuard>,
    /// `SyncStats::maintenance_holds` when a maintenance install holds the section: made even
    /// again before the mutex is released.
    maintenance: Option<&'a std::sync::atomic::AtomicU64>,
    /// The hold's anatomy while lock statistics are on, ended just before the release and
    /// recorded into the engine's counters just after it.
    anatomy: Option<(anatomy::Recorder, &'a anatomy::AnatomyStats)>,
    /// Shared read lock held while in the commit section so direct-run bulk loads can install
    /// a manifest edit atomically without racing commits (dropped after the commit mutex).
    _bulk: Option<rizzdb_sync::sync::RwLockReadGuard<'a, ()>>,
    _bulk_rank: Option<rizzdb_sync::locks::RankGuard>,
    /// Retired derived-index snapshots deferred until after `CommitSection` is released so
    /// closing segment file handles / evicting cache entries never runs inside the commit section.
    retired_snaps: Vec<Box<dyn std::any::Any + Send>>,
}

impl CommitGuard<'_> {
    /// Defers dropping a retired snapshot value until after `CommitSection` is released.
    pub(crate) fn defer_drop<T: Send + 'static>(&mut self, val: T) {
        self.retired_snaps.push(Box::new(val));
    }

    /// Labels the hold for the anatomy (no-op with lock statistics off).
    pub(crate) fn set_kind(&mut self, kind: anatomy::SectionKind) {
        if let Some((r, _)) = &mut self.anatomy {
            r.set_kind(kind);
        }
    }

    /// Attributes the time since the previous mark to `phase` (no-op with lock statistics
    /// off).
    pub(crate) fn mark(&mut self, phase: anatomy::CommitPhase) {
        if let Some((r, _)) = &mut self.anatomy {
            r.mark(phase);
        }
    }

    /// Marks the WAL write just done, split into append and sync (no-op with lock statistics
    /// off).
    pub(crate) fn mark_wal(&mut self) {
        if let Some((r, _)) = &mut self.anatomy {
            let last = self
                .timed
                .as_ref()
                .expect("held until dropped")
                .durable
                .wal_last_write();
            r.mark_wal(last);
        }
    }
}

impl std::ops::Deref for CommitGuard<'_> {
    type Target = CommitSection;
    fn deref(&self) -> &CommitSection {
        self.timed.as_ref().expect("held until dropped")
    }
}

impl std::ops::DerefMut for CommitGuard<'_> {
    fn deref_mut(&mut self) -> &mut CommitSection {
        self.timed.as_mut().expect("held until dropped")
    }
}

impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        if let Some(holds) = self.maintenance.take() {
            holds.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        // The hold ends here (its clock read before the release); it is recorded after the
        // release, so the recording is not part of the section.
        let anatomy = self
            .anatomy
            .take()
            .map(|(recorder, stats)| (recorder.finish(), stats));
        let retired_snaps = std::mem::take(&mut self.retired_snaps);
        drop(self.timed.take());
        drop(self.flag.take());
        drop(self._bulk.take());
        drop(self._bulk_rank.take());
        if let Some((anatomy, stats)) = anatomy {
            stats.record(&anatomy);
        }
        drop(retired_snaps);
    }
}

/// A handle to the transactional engine. Background tasks hold a weak reference to the shared
/// state; closing the handle ([`Engine::close`], or dropping it) closes the engine (ADR-0039
/// decision 3, ADR-0042 decision 6), while [`Session`]s and their transactions may keep the
/// shared state alive.
pub struct Engine {
    inner: std::sync::Arc<EngineInner>,
    /// `Engine::close` or `Engine::close_shared` ran: the drop closes nothing.
    closed: AtomicBool,
}

impl Drop for Engine {
    /// The close without [`Engine::close`]: the same steps, and its result goes to the event
    /// sink as [`Event::Closed`] instead of to a caller.
    fn drop(&mut self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let error = self.inner.shut_down().err();
        self.inner.config.events.event(&Event::Closed { error });
    }
}

impl std::ops::Deref for Engine {
    type Target = EngineInner;
    fn deref(&self) -> &EngineInner {
        &self.inner
    }
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl Engine {
    /// Returns whether the engine's row-lock table has zero active locks or waiters (Shuttle tests).
    #[cfg(all(test, shuttle))]
    pub(crate) fn inner_row_locks_is_empty(&self) -> bool {
        self.inner.row_locks.is_empty()
    }

    /// Wraps the inner state (which keeps a weak reference to itself for the tasks it spawns)
    /// and spawns one maintenance task per existing representation.
    fn start(
        mut inner: EngineInner,
        dir_lock: Box<dyn rizzdb_log::VfsLock>,
        initial_names: Option<&[String]>,
    ) -> Result<Self> {
        inner.dir_lock = Some(dir_lock);
        let inner = std::sync::Arc::new_cyclic(|weak: &std::sync::Weak<EngineInner>| {
            inner.tasks.weak = weak.clone();
            inner
        });
        // An LSM flush makes its memtable's `freeze_ts` durable before it installs.
        let weak = std::sync::Arc::downgrade(&inner);
        let hook: lsm::DurableHook = std::sync::Arc::new(move |ts: Timestamp| {
            let Some(engine) = weak.upgrade() else {
                return Ok(());
            };
            if engine.durable_ts() >= ts {
                return Ok(());
            }
            engine.sync().map(|_| ())
        });
        let fresh = inner.lsm_env.durable.set(hook).is_ok();
        assert!(fresh, "an LSM environment serves one engine");
        inner.reconcile_memory_budget();
        let _ = initial_names;
        for store in inner.derived_stores() {
            for id in store.all_index_ids() {
                inner.add_rep(RepId::Index(id));
            }
        }
        for rep in inner.rep_ids() {
            inner.spawn_task(rep);
        }
        inner.spawn_wal_spare_task();
        inner.spawn_gc_task();
        inner.spawn_scrub_task();
        // After recovery's re-persist: one storage task per LSM table.
        for storage in inner.storage_tables() {
            inner.spawn_storage_task(storage.table());
        }
        // Start builds for ordered indexes recovery left neither ready nor dropped.
        inner.start_index_builds();
        Ok(Self {
            inner,
            closed: AtomicBool::new(false),
        })
    }

    /// Closes the engine (ADR-0042 decision 6): (1) stops new work and waits for every step in
    /// flight (the storage gate's barrier); (2) runs each compaction job in memory to its
    /// install (one job per tree, not the backlog); (3) stops the tasks and shuts an owned pool
    /// down, holding no engine lock; (4) seals the WAL in the commit section: every assigned
    /// commit is durable and the last frames lie in a segment that is not the last one.
    /// Afterwards no task runs and no compaction job is in memory (I4). Sessions and
    /// transactions alive after it get `Closed` at `begin*` and at commit; the directory lock
    /// is released with the last of them. Dropping the engine without `close` runs the same
    /// steps and sends the result to the event sink.
    ///
    /// # Errors
    ///
    /// The first of: a compaction job's error from step 2, the seal's error from step 4
    /// (`Poisoned` for a poisoned engine, which is not sealed), and the first unresolved
    /// background failure ([`EngineInner::background_errors`]). The engine is closed in every
    /// case; a next open recovers as after a crash where the seal failed.
    pub fn close(self) -> Result<()> {
        self.close_shared()
    }

    /// Idempotently closes the engine through a shared reference (used by facade handles such as
    /// `Database::close` when `Engine` is wrapped in an `Arc`). Subsequent calls return `Ok(())`.
    ///
    /// # Errors
    ///
    /// Same as [`Engine::close`].
    pub fn close_shared(&self) -> Result<()> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.inner.shut_down()
    }

    /// Stops background tasks and marks the engine closed without finishing compaction jobs,
    /// sealing the WAL, or flushing derived index deltas to `.seg` files.
    ///
    /// Use before `drop(engine)` and `SimVfs::crash*()` in crash tests so `Drop` does not convert
    /// an active engine state into a clean-shutdown image.
    #[cfg(feature = "testing")]
    pub fn abort_without_shutdown(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.inner.close();
        self.inner.stop_tasks();
        if self.inner.tasks.owned_executor
            && let Some(executor) = &self.inner.tasks.executor
        {
            executor.shutdown();
        }
    }

    /// Whether the engine has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.inner.close.is_closed()
    }

    /// A handle for owned transactions (ADR-0039 decision 2): it does not borrow the engine,
    /// and its transactions are `Send + 'static`.
    pub fn session(&self) -> Session {
        Session::new(self.inner.clone())
    }

    /// Creates a database in an empty directory. The directory's lock is taken first
    /// (ADR-0038), before any other file operation. The directory's own entry is durable when
    /// `vfs` created it: `StdVfs::new` syncs the parent of each directory it creates.
    ///
    /// # Errors
    ///
    /// `DatabaseLocked` while another engine holds the directory (in this process or
    /// another); `DatabaseExists` (a directory that holds a database, a manifest of an older
    /// format among them); `DirectoryNotEmpty` naming a file that is not a leftover of an
    /// interrupted `create`, or a sub-directory or link (nothing is removed then);
    /// `UnsupportedFormat` for a manifest of a newer format and `Unsupported` for a newer
    /// binary's manifest; the bootstrap's I/O errors.
    pub fn create(vfs: std::sync::Arc<dyn Vfs>, mut config: EngineConfig) -> Result<Self> {
        let dir_lock = vfs.lock()?;
        config.lsm.validate()?;
        config.resolve_preallocation(vfs.as_ref());
        let counters = std::sync::Arc::<storage::StorageCounters>::default();
        let vfs = checked_vfs::CheckedVfs::wrap(vfs, counters.vfs_counters());
        if config.row_storage.is_lsm() {
            config.durable.segment_size = config.durable.segment_size.min(config.lsm.segment_cap());
        }
        let (durable, checkpointer) = Durable::create(vfs.clone(), config.durable.clone())?;
        let locks = std::sync::Arc::new(locks::LockStats::new(config.lock_stats));
        let env = open::lsm_env(vfs.clone(), checkpointer.retire_queue(), &config, counters);
        Self::start(
            EngineInner::from_parts(
                durable,
                checkpointer,
                std::sync::Arc::default(),
                std::collections::BTreeMap::new(),
                locks,
                config,
                vfs,
                env,
                std::collections::BTreeMap::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
            dir_lock,
            None,
        )
    }

    /// Opens and recovers a database: every table's authority is opened from its manifest
    /// component (rows streamed from its file), the WAL is replayed into the authorities
    /// (validated against them at `commit_ts − 1`, with `config.durable.invalid_record`
    /// deciding what a failing record does), and the recovered state is re-persisted through
    /// the engine checkpoint if anything was replayed. The engine keeps no second copy of the
    /// rows.
    ///
    /// # Errors
    ///
    /// - `DatabaseLocked` while another engine holds the directory (the lock is taken before
    ///   any other file operation; ADR-0038);
    /// - `Unsupported` naming the bound for an invalid `config.lsm` group bound
    ///   ([`LsmConfig::validate`]), before recovery reads a file;
    /// - the errors of `rizzdb_log::recovery::{plan, replay, finish}`: among them
    ///   `ManifestMissing` and `NotADatabase`; `UnsupportedFormat` naming the file for a
    ///   manifest, a WAL segment the replay must read or a record payload of another format,
    ///   older or newer (a manifest's and a segment's before recovery writes anything, a
    ///   payload's met during replay, after the pre-replay lease extension); `Unsupported` for
    ///   a newer binary's manifest entries, and for a truncated or torn-tail recovery whose
    ///   current manifest is not durable at the recovered state;
    /// - `CheckpointCorrupted` for a component file that is not what its manifest recorded,
    ///   or for a table whose component kind (full-state or LSM) does not match its storage;
    /// - `StorageCorrupted` naming the run for an LSM component whose run fails its checks;
    /// - `Unsupported` for a table stored as an LSM tree (its component, or its definition)
    ///   when `config.row_storage` is `RowStorage::Reference` (`testing` only); under `RowStorage::Lsm` an
    ///   LSM component is opened;
    /// - the re-persist checkpoint's errors.
    pub fn open(vfs: std::sync::Arc<dyn Vfs>, mut config: EngineConfig) -> Result<Self> {
        let dir_lock = vfs.lock()?;
        config.lsm.validate()?;
        config.resolve_preallocation(vfs.as_ref());
        let (inner, initial_names) = recovery::open(vfs, config)?;
        Self::start(inner, dir_lock, Some(&initial_names))
    }
}

/// The engine's shared state; reached through [`Engine`].
pub struct EngineInner {
    config: EngineConfig,
    /// The executor, the engine's own weak reference and the tasks it spawns (`Tasks`).
    tasks: Tasks,
    /// The bitmap indexes, their counters and maintenance mutexes (`Representations`).
    pub(crate) reps: Representations,
    /// The commit section and the commit pipeline's state (`CommitPipeline`).
    pub(crate) commit: CommitPipeline,
    /// The checkpoint-run and manifest mutexes and the checkpoint task's marks (`Checkpoints`).
    pub(crate) checkpoint: Checkpoints,
    /// The database directory (component files are written in place).
    vfs: std::sync::Arc<dyn Vfs>,
    /// **Test only:** the test hooks and probes (`Hooks`).
    #[cfg(feature = "testing")]
    hooks: Hooks,
    /// The snapshot registry, the GC horizons and mutex, the transaction ids (`Snapshots`).
    pub(crate) snapshots: Snapshots,
    /// The catalog and every table's authority (a catalog lock, not held across row work).
    pub(crate) catalog: rizzdb_sync::cell::RootCell<CatalogSnapshot>,
    /// Lock wait and hold statistics (ADR-0019), shared with authorities, the registry and
    /// subscriptions.
    pub(crate) locks: std::sync::Arc<locks::LockStats>,
    /// What the recovery that opened the engine found and did (default after `create`).
    recovery: RecoveryReport,
    /// What the LSM authorities share (directory, retire queue, block cache).
    pub(crate) lsm_env: std::sync::Arc<lsm::LsmEnv>,
    /// The ordered-index builds (`IndexBuilds`).
    builds: IndexBuilds,
    /// Engine-managed segmented bitmap & facet indexes (`ADR-0083`).
    pub(crate) bitmap_segments: bitmap_segments::BitmapSegmentStore,
    /// Engine-managed persistent full-text search indexes (`FtsStore`).
    pub(crate) fts: fts::FtsStore,
    /// Engine-managed persistent dynamic JSON path bitmap indexes (`ADR-0049`).
    pub(crate) json_bitmaps: json_bitmap::JsonBitmapStore,
    /// Engine-wide catalog of committed `.blb` out-of-row blob files (`ADR-0089`).
    pub(crate) blobs: std::sync::Arc<blobs::BlobCatalog>,
    /// Shared out-of-row blob reader backed by the engine's `CheckedVfs` (`ADR-0089`).
    pub(crate) blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
    /// Sharded in-memory row-lock table (`ADR-0082`).
    pub(crate) row_locks: std::sync::Arc<lock_table::RowLockTable>,
    /// Process-unique monotonic engine instance identity (`ADR-0103`).
    engine_id: u64,
    /// Per-engine SQL plan and write-template caches owned by this engine instance (`ADR-0103`).
    sql_caches: std::sync::OnceLock<Box<dyn std::any::Any + Send + Sync>>,
    /// The close's `closed` flag and storage gate (ADR-0039 decision 3; `crate::close`).
    pub(crate) close: close::CloseState,
    /// The directory's lock (ADR-0038 and ADR-0039 decision 4), taken before any other file
    /// operation of `create`/`open` and set by `Engine::start` (`None` only before it).
    /// Declared last, so it is released after every other field, when the last `Engine`,
    /// session or transaction drops: another process cannot open the directory while a stale
    /// transaction still reads its files.
    dir_lock: Option<Box<dyn rizzdb_log::VfsLock>>,
}

/// [`EngineInner`]'s commit section and commit pipeline: the timestamps, the durability leader,
/// the WAL's spare segment and appended-bytes counter, the maintenance priority gate and the
/// section's statistics.
struct CommitPipeline {
    /// Commit-section anatomy (recorded with lock statistics on).
    anatomy: anatomy::AnatomyStats,
    /// The slowest commits per window (recorded with lock statistics on).
    pub(crate) commit_times: anatomy::CommitTimes,
    /// Maintenance installs waiting for the commit mutex (maintenance priority, ADR-0016
    /// amendment 10); committers wait on `priority_gate` while it is nonzero.
    pub(crate) maintenance_waiting: std::sync::atomic::AtomicUsize,
    /// Notified when a waiting maintenance install got the commit mutex.
    priority_gate: (
        rizzdb_sync::sync::EngineMutex<()>,
        rizzdb_sync::sync::EngineCondvar,
    ),
    /// `true` while a chunked commit (`ADR-0081`) has been popped from `section.queue` and is
    /// streaming into authorities outside `CommitSection`; notified when `visible_ts` advances.
    chunked_publish: (
        rizzdb_sync::sync::EngineMutex<bool>,
        rizzdb_sync::sync::EngineCondvar,
    ),
    /// Shared by commit sections; held exclusively only while a direct-run bulk load installs its
    /// manifest edit and advances the commit watermarks atomically (rank `BULK_GATE`, ADR-0051).
    pub(crate) bulk_gate: rizzdb_sync::sync::RwLock<()>,
    /// The commit section; a plain std mutex normally, shuttle mutex under `--cfg shuttle`.
    pub(crate) section: rizzdb_sync::sync::EngineMutex<CommitSection>,
    /// Every commit at or below it is applied, represented and published; snapshots read at it
    /// (ADR-0023 decision 1).
    pub(crate) visible_ts: AtomicU64,
    /// The highest `commit_ts` handed out and appended to the WAL; written in the commit
    /// section only (ADR-0023 decision 1).
    pub(crate) assigned_ts: AtomicU64,
    /// Every commit at or below it is synced to the WAL; monotonic (`fetch_max`), frozen after
    /// a sync failure (ADR-0023 decisions 1 and 2.3).
    pub(crate) durable_ts: AtomicU64,
    /// The publish queue's oldest `Sync` timestamp (`pipeline::NO_PENDING_SYNC` if none);
    /// written in the commit section, read by committers outside it.
    pub(crate) lowest_pending_sync: AtomicU64,
    /// Prepares the next preallocated WAL segment outside the commit section (`None` without
    /// preallocation): a background task, or `maintain_storage`.
    pub(crate) wal_spare: Option<rizzdb_log::wal::SpareMaker>,
    /// The durability leader and the sync-point cell (`LockClass::Durability`).
    pub(crate) leader: pipeline::DurabilityLeader<rizzdb_log::wal::SyncPoint>,
    /// The WAL's appended-bytes counter (`Durable::appended_counter`).
    pub(crate) wal_appended: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The WAL's segment list (`Durable::wal_segment_list`; WAL retained).
    pub(crate) wal_segments: rizzdb_log::wal::SegmentList,
    /// Cloneable WAL appender for writing `KIND_TXN_CHUNK` and `KIND_TXN_ABORT` frames outside
    /// the global commit lock (`ADR-0081`).
    pub(crate) wal_appender: rizzdb_log::WalAppender,
    /// Cloneable WAL retention hold pool for keeping segments that hold in-flight or unflushed
    /// chunked transactions (`ADR-0081`).
    pub(crate) wal_holds: rizzdb_log::checkpoint::WalHoldPool,
}

/// [`EngineInner`]'s representations.
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
struct Representations {
    /// Per representation, the maintenance mutex (`try_lock`): a task and a caller of
    /// `maintain()` never maintain the same representation at once; the only structural
    /// setter of index bits holds it.
    maintenance: std::sync::Mutex<
        std::collections::BTreeMap<RepId, std::sync::Arc<rizzdb_sync::sync::EngineMutex<()>>>,
    >,
    /// Run-wide index counters.
    pub(crate) index_stats: std::sync::Arc<IndexStats>,
    /// Run-wide counters of the synchronous framework.
    pub(crate) sync_stats: std::sync::Arc<SyncStats>,
}

/// [`EngineInner`]'s snapshots, GC and retention.
struct Snapshots {
    /// The highest conflict horizon GC published; commits prune the recent-change table up to
    /// it (ADR-0017). GC never takes the commit mutex.
    pub(crate) conflict_horizon: AtomicU64,
    /// The version horizon GC last pruned the authorities at (`fetch_max` after the prune,
    /// Release); representation tasks load it fresh for their own prunes.
    pub(crate) version_horizon: AtomicU64,
    pub(crate) registry: Arc<SnapshotRegistry>,
    /// Serializes `gc()` (lock order: GC mutex, then one registry, authority or
    /// index lock at a time).
    gc: rizzdb_sync::sync::EngineMutex<()>,
    retention: RetentionCounters,
    next_txn_id: AtomicU64,
}

/// [`EngineInner`]'s checkpoint state.
struct Checkpoints {
    /// The checkpoint-run mutex (rank 1): serializes `checkpoint()` calls for their whole
    /// duration; taken by nothing else. Checkpoints read rows from a maintenance pin outside
    /// the commit section.
    checkpoint_run: rizzdb_sync::sync::EngineMutex<()>,
    /// The manifest mutex (rank 6; ADR-0012's single writer of manifests): held for id
    /// allocation, an install and cleanup, never while a commit, store or authority lock is
    /// held; the commit section never takes it.
    manifest: rizzdb_sync::sync::EngineMutex<Checkpointer>,
    /// `wal_appended` at the last checkpoint capture (the checkpoint task's WAL-volume rule).
    pub(crate) checkpoint_wal_mark: std::sync::atomic::AtomicU64,
    /// Steps of the last checkpoint capture (tables + representations; work-bound test).
    #[cfg(feature = "testing")]
    capture_steps: std::sync::atomic::AtomicU64,
}

/// [`EngineInner`]'s executor and background tasks.
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
struct Tasks {
    /// The executor running the background tasks (from `EngineConfig::maintenance`; `None`
    /// under `Maintenance::Manual`).
    executor: Option<std::sync::Arc<dyn Executor>>,
    /// Whether the engine built the executor (`Maintenance::Background`): it shuts it down
    /// after stopping its tasks.
    owned_executor: bool,
    /// This state itself, for the tasks it spawns (`Arc::new_cyclic`).
    weak: std::sync::Weak<EngineInner>,
    /// One maintenance task per representation; emptied by `Engine::drop`, after which no task
    /// is spawned.
    tasks: std::sync::Mutex<Option<std::collections::BTreeMap<RepId, TaskHandle>>>,
    /// Whether a background executor runs maintenance.
    background: AtomicBool,
    /// The storage tasks (one per LSM table) and the checkpoint task (spawned with the first
    /// LSM table); emptied by `Engine::drop`.
    /// Shared with build tasks, which remove their own handle once finished.
    storage_tasks: StorageTasks,
    /// Registered with the clock (`Clock::on_advance`): a `SimClock` move wakes stalled
    /// committers so they re-read the clock.
    _clock_wake: std::sync::Arc<dyn Fn() + Send + Sync>,
    /// Set when a commit woke the checkpoint task for the WAL-volume rule and its step has not
    /// started since (so only the commit that crosses the volume wakes it).
    checkpoint_woken: AtomicBool,
    /// Rollovers that used a WAL spare when a commit last looked (a change wakes the spare
    /// task).
    spares_seen: AtomicU64,
    /// The GC task's due rule (ADR-0042 decision 3; a leaf lock, never held across a pass).
    gc_task: rizzdb_sync::sync::Mutex<retention::GcTaskState>,
    /// Incremental background checksum scrubbing state and counters.
    scrub: verify::ScrubState,
    /// The tasks' unresolved failures (ADR-0042 decision 4).
    errors: events::BackgroundErrors,
    /// What the tasks' last steps found (`Engine::settle`).
    settle: settle::SettleState,
}

/// State of an ordered-index online build (`crate::build`): either actively building or failed
/// with the terminal error `wait_index_ready` returns.
enum IndexBuildEntry {
    Active(std::sync::Arc<rizzdb_sync::sync::EngineMutex<build::BuildJob>>),
    Failed {
        err: rizzdb_core::Error,
        /// For auto-drop failures recorded before `swap_for_ddl`, `wait_index_ready` waits until
        /// `visible_ts >= t` so callers never observe the failure before the drop is visible.
        wait_visible_ts: Option<rizzdb_core::Timestamp>,
    },
}

/// [`EngineInner`]'s ordered-index builds (`crate::build`): a single leaf-locked state map
/// tracking active jobs and terminal build failures atomically.
#[derive(Default)]
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
struct IndexBuilds {
    // lock: leaf (ordered-index build state map)
    entries: std::sync::Mutex<std::collections::BTreeMap<rizzdb_core::IndexId, IndexBuildEntry>>,
}

impl IndexBuilds {
    fn lock_entries(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<rizzdb_core::IndexId, IndexBuildEntry>>
    {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn insert_active(
        &self,
        id: rizzdb_core::IndexId,
        job: std::sync::Arc<rizzdb_sync::sync::EngineMutex<build::BuildJob>>,
    ) {
        self.lock_entries().insert(id, IndexBuildEntry::Active(job));
    }

    pub(crate) fn active_ids(&self) -> Vec<rizzdb_core::IndexId> {
        self.lock_entries()
            .iter()
            .filter_map(|(&id, entry)| matches!(entry, IndexBuildEntry::Active(_)).then_some(id))
            .collect()
    }

    pub(crate) fn active_job(
        &self,
        id: rizzdb_core::IndexId,
    ) -> Option<std::sync::Arc<rizzdb_sync::sync::EngineMutex<build::BuildJob>>> {
        match self.lock_entries().get(&id) {
            Some(IndexBuildEntry::Active(job)) => Some(job.clone()),
            Some(IndexBuildEntry::Failed { .. }) | None => None,
        }
    }

    pub(crate) fn failure(
        &self,
        id: rizzdb_core::IndexId,
    ) -> Option<(rizzdb_core::Error, Option<rizzdb_core::Timestamp>)> {
        match self.lock_entries().get(&id) {
            Some(IndexBuildEntry::Failed {
                err,
                wait_visible_ts,
            }) => Some((err.clone(), *wait_visible_ts)),
            Some(IndexBuildEntry::Active(_)) | None => None,
        }
    }

    /// Removes `id` only if it is currently `Active`, leaving any recorded `Failed` state intact.
    pub(crate) fn finish_active(&self, id: rizzdb_core::IndexId) {
        let mut entries = self.lock_entries();
        if matches!(entries.get(&id), Some(IndexBuildEntry::Active(_))) {
            entries.remove(&id);
        }
    }

    /// Atomically transitions `id` to `Failed`, replacing any active build entry.
    pub(crate) fn record_failure(&self, id: rizzdb_core::IndexId, err: rizzdb_core::Error) {
        self.lock_entries().insert(
            id,
            IndexBuildEntry::Failed {
                err,
                wait_visible_ts: None,
            },
        );
    }

    /// Applies DDL index drops atomically under the single state map: clears entries for dropped
    /// indexes, optionally records `drop_failure` as `Failed` gated on `visible_ts`, and returns
    /// any active jobs whose temporary files must be retired outside `CommitSection`.
    ///
    /// **Ordering invariant:** Must run BEFORE `catalog::swap_for_ddl` inside `CommitSection` so
    /// no concurrent `wait_index_ready` can observe `index_dropped == true` before `drop_failure`
    /// is recorded.
    pub(crate) fn apply_ddl_drops(
        &self,
        dropped: impl IntoIterator<Item = rizzdb_core::IndexId>,
        drop_failure: Option<&(rizzdb_core::IndexId, rizzdb_core::Error)>,
        visible_ts: rizzdb_core::Timestamp,
    ) -> Vec<std::sync::Arc<rizzdb_sync::sync::EngineMutex<build::BuildJob>>> {
        let mut entries = self.lock_entries();
        let mut retired_jobs = Vec::new();
        for id in dropped {
            if let Some(IndexBuildEntry::Active(job)) = entries.remove(&id) {
                retired_jobs.push(job);
            }
        }
        if let Some((failed_id, err)) = drop_failure
            && let Some(IndexBuildEntry::Active(job)) = entries.insert(
                *failed_id,
                IndexBuildEntry::Failed {
                    err: err.clone(),
                    wait_visible_ts: Some(visible_ts),
                },
            )
        {
            retired_jobs.push(job);
        }
        retired_jobs
    }
}

/// [`EngineInner`]'s test hooks and probes.
#[cfg(feature = "testing")]
struct Hooks {
    /// **Test only:** runs before every checkpoint chunk read (deterministic interleaving).
    checkpoint_hook: std::sync::Mutex<Option<CheckpointHook>>,
    /// **Test only:** runs in the checkpoint task's step before it takes the checkpoint-run
    /// mutex (`EngineInner::set_checkpoint_step_probe`).
    checkpoint_step_probe: std::sync::Mutex<Option<CheckpointHook>>,
    /// **Test only:** runs once in an ordered-index read between its entry read and its row
    /// fetch (`EngineInner::set_index_read_probe`).
    index_read_probe: std::sync::Mutex<Option<CheckpointHook>>,
    /// **Test only:** run before every backfill scan chunk.
    build_hook: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// **Test only:** run in an ordered create's drained section just before its
    /// `CreateIndex` append.
    create_index_hook: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// **Test only:** run in an index drop after its section, before the index leaves the
    /// maps.
    drop_index_hook: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// **Test only:** run at each point of a backup (`crate::backup`).
    backup_hook: std::sync::Mutex<Option<BackupHook>>,
    /// **Test only:** called with `true` right after a checkpoint capture entered the commit
    /// section and with `false` right before it leaves it (`EngineInner::set_capture_probe`).
    capture_probe: CaptureProbeCell,
}

/// The storage-side tasks' handles (`None` once stopped).
type StorageTasks =
    std::sync::Arc<std::sync::Mutex<Option<std::collections::BTreeMap<StorageTask, TaskHandle>>>>;

/// A storage-side task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum StorageTask {
    /// The storage task of an LSM table.
    Table(TableId),
    /// The engine's checkpoint task.
    Checkpoint,
    /// Prepares preallocated WAL segments.
    WalSpare,
    /// The online build of an ordered index (`crate::build`).
    Build(rizzdb_core::IndexId),
    /// Version garbage collection (ADR-0042 decision 3).
    Gc,
    /// Rate-limited background checksum scrubbing.
    Scrub,
}

/// Spawns a task into `map` under `key`: nothing once the map is stopped (`None`,
/// `Engine::drop`) or, with `once`, while it holds `key`. The executor's lock is taken with the
/// map's lock released (the pool's lock is a leaf); a task spawned while the map was stopped,
/// or for a `once` key another thread inserted meanwhile, is stopped again.
fn spawn_into<K: Ord>(
    map: &std::sync::Mutex<Option<std::collections::BTreeMap<K, TaskHandle>>>,
    key: K,
    once: bool,
    spawn: impl FnOnce() -> TaskHandle,
) {
    let lock = || {
        map.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    match lock().as_ref() {
        None => return,
        Some(m) if once && m.contains_key(&key) => return,
        Some(_) => {}
    }
    let mut handle = spawn();
    {
        let mut m = lock();
        if let Some(m) = m.as_mut()
            && !(once && m.contains_key(&key))
        {
            m.insert(key, handle);
            return;
        }
    }
    handle.stop();
}

impl std::fmt::Debug for EngineInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("visible_ts", &self.visible_ts())
            .finish_non_exhaustive()
    }
}

enum DrainResult {
    Drained,
    PublishChunked(Box<pipeline::Pending>, bool),
    WaitChunked,
    Poisoned,
}

pub(crate) enum BulkDrain<'a> {
    Drained(Box<CommitGuard<'a>>),
    PublishChunked(Box<pipeline::Pending>, bool),
    WaitChunked,
    Poisoned,
}

impl EngineInner {
    /// Process-unique monotonic engine instance identity (`ADR-0103`).
    #[must_use]
    pub fn engine_id(&self) -> u64 {
        self.engine_id
    }

    /// Lazily initializes and returns the engine-owned SQL cache container (`ADR-0103`).
    pub fn sql_caches<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> Option<&T> {
        self.sql_caches
            .get_or_init(|| Box::new(init()))
            .downcast_ref::<T>()
    }

    /// What the recovery that opened the engine found and did (default after `create`):
    /// replayed records, torn tail, re-persist, orphans, and the loss of a
    /// `StopBefore` recovery ([`RecoveryReport::truncated`]).
    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.recovery
    }

    /// The current catalog snapshot (one root-cell load, `LockClass::Catalog`, ADR-0019: no
    /// work). In a commit section, the section's copy is the same snapshot.
    pub(crate) fn catalog_snapshot(&self) -> Arc<CatalogSnapshot> {
        self.catalog.load(&self.locks)
    }

    /// The latest committed catalog version (one root-cell load, no I/O).
    pub fn catalog_version(&self) -> rizzdb_core::CatalogVersion {
        self.catalog_snapshot().catalog.latest_catalog_version()
    }

    /// Locks the commit section, timed, without draining; `None` if the mutex is poisoned.
    /// While the guard lives, this thread is inside the commit section: its holds report no
    /// work and authority reads are engine bugs (ADR-0019 amendment 2).
    fn lock_section(&self) -> Option<CommitGuard<'_>> {
        self.lock_section_mode(true)
    }

    fn lock_section_mode(&self, take_bulk_read: bool) -> Option<CommitGuard<'_>> {
        let (_bulk_rank, _bulk) = if take_bulk_read {
            let r = rizzdb_sync::locks::ranked(locks::rank::BULK_GATE);
            let g = rizzdb_sync::sync::read(&self.commit.bulk_gate);
            (Some(r), Some(g))
        } else {
            (None, None)
        };
        let flag = rizzdb_sync::locks::enter_commit_section();
        let timed = self
            .locks
            .lock_std(&self.commit.section, LockClass::Commit)?;
        let anatomy = self
            .locks
            .enabled()
            .then(|| (anatomy::Recorder::start(), &self.commit.anatomy));
        Some(CommitGuard {
            timed: Some(timed),
            flag: Some(flag),
            maintenance: None,
            anatomy,
            _bulk,
            _bulk_rank,
            retired_snaps: Vec::new(),
        })
    }

    /// The commit section **without draining**: for the commit's sequence and publish steps
    /// and the test getters (`wal_sync_stats`, `conflict_table_len`, `subscription_count`). It
    /// skips the maintenance priority gate. Commits may be in flight (`visible_ts ≤
    /// assigned_ts`). `None` if the mutex is poisoned.
    pub(crate) fn sequence_section(&self) -> Option<CommitGuard<'_>> {
        self.lock_section()
    }

    /// The commit section for every holder but the sequence and publish steps (ADR-0023
    /// decision 3): takes the mutex, then **drains** the pipeline. If `durable_ts <
    /// assigned_ts` it syncs to `assigned_ts` itself (it never waits for an outside leader),
    /// then it publishes the whole queue, so the holder sees the quiescent state
    /// `visible_ts == assigned_ts == durable_ts == durable meta` and nothing persisted covers a
    /// timestamp above `durable_ts`. `None` if the mutex is poisoned, or if the engine is
    /// poisoned with commits in flight or not durable (the drain cannot finish).
    pub(crate) fn commit_section(&self) -> Option<CommitGuard<'_>> {
        self.commit_section_mode(true)
    }

    /// Like [`EngineInner::commit_section`] when the caller already holds `bulk_gate`'s write
    /// lock.
    pub(crate) fn commit_section_under_bulk_gate(&self) -> Option<CommitGuard<'_>> {
        self.commit_section_mode(false)
    }

    /// Single-attempt drain under an already-held `bulk_gate` write lock: yields any queued or
    /// active chunked commit so the caller can release `bulk_gate` before running heavy chunked
    /// L0 flush I/O or waiting on `chunked_publish`.
    pub(crate) fn try_commit_section_under_bulk_gate(&self) -> BulkDrain<'_> {
        let Some(mut section) = self.lock_section_mode(false) else {
            return BulkDrain::Poisoned;
        };
        match self.drain_or_chunked(&mut section) {
            DrainResult::Drained => BulkDrain::Drained(Box::new(section)),
            DrainResult::PublishChunked(pending, has_consumers) => {
                drop(section);
                BulkDrain::PublishChunked(pending, has_consumers)
            }
            DrainResult::WaitChunked => {
                drop(section);
                BulkDrain::WaitChunked
            }
            DrainResult::Poisoned => BulkDrain::Poisoned,
        }
    }

    fn is_chunked_publishing(&self) -> bool {
        *self
            .commit
            .chunked_publish
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn wait_chunked_publish_done(&self) {
        let mut guard = self
            .commit
            .chunked_publish
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *guard && !self.close.is_poisoned() {
            guard = self
                .commit
                .chunked_publish
                .1
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn commit_section_mode(&self, take_bulk_read: bool) -> Option<CommitGuard<'_>> {
        loop {
            let mut section = self.lock_section_mode(take_bulk_read)?;
            match self.drain_or_chunked(&mut section) {
                DrainResult::Drained => return Some(section),
                DrainResult::PublishChunked(pending, has_consumers) => {
                    drop(section);
                    self.publish_chunked_unlocked(*pending, has_consumers);
                }
                DrainResult::WaitChunked => {
                    drop(section);
                    self.wait_chunked_publish_done();
                }
                DrainResult::Poisoned => return None,
            }
        }
    }

    /// The drain of [`EngineInner::commit_section`]: syncs any unsynced assigned commits,
    /// publishes ordinary commits in `commit_ts` order, and yields any chunked commit (`ADR-0081`)
    /// so the caller drops `CommitGuard` before streaming batches and flushing memtables.
    fn drain_or_chunked(&self, section: &mut CommitGuard<'_>) -> DrainResult {
        let assigned = self.commit.assigned_ts.load(Ordering::Acquire);
        let quiescent = |e: &Self| {
            e.commit.visible_ts.load(Ordering::Acquire) == assigned
                && e.commit.durable_ts.load(Ordering::Acquire) >= assigned
        };
        if !quiescent(self) {
            if self.close.is_poisoned() {
                return DrainResult::Poisoned;
            }
            if self.commit.durable_ts.load(Ordering::Acquire) < assigned {
                // The holder's own sync (no wait cycle with a leader): the sync point covers
                // everything assigned, since nothing is sequenced while the section is held.
                match section.durable.sync_point().and_then(|p| p.sync()) {
                    Ok(through) => {
                        debug_assert_eq!(through.get(), assigned, "the WAL is appended through");
                        self.commit
                            .durable_ts
                            .fetch_max(through.get(), Ordering::AcqRel);
                        self.commit.leader.wake_all(&self.locks);
                    }
                    Err(_) => {
                        self.poison();
                        return DrainResult::Poisoned;
                    }
                }
            }
            if let Some((pending, has_consumers)) = self.publish_ready_or_chunked(section) {
                return DrainResult::PublishChunked(Box::new(pending), has_consumers);
            }
            if !quiescent(self) {
                if !self.close.is_poisoned() && self.is_chunked_publishing() {
                    return DrainResult::WaitChunked;
                }
                return DrainResult::Poisoned;
            }
        }
        debug_assert!(section.queue.is_empty(), "drained");
        // (A DDL whose sync failed appended without advancing `assigned_ts`; it poisoned.)
        debug_assert!(
            self.close.is_poisoned() || section.durable.meta().visible_ts.get() == assigned,
            "the durable meta is appended through assigned_ts"
        );
        DrainResult::Drained
    }

    /// Poisons the engine and wakes every waiter of the durability leader (ADR-0023 decision
    /// 6).
    pub(crate) fn poison(&self) {
        self.close.poison();
        self.commit.leader.wake_all(&self.locks);
        let _guard = self
            .commit
            .chunked_publish
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.commit.chunked_publish.1.notify_all();
    }

    /// Guard that poisons the engine lifecycle if the current scope unwinds.
    pub(crate) fn poison_on_unwind(&self) -> PoisonOnUnwind<'_> {
        PoisonOnUnwind(self.close.poison_flag())
    }

    /// Publishes ordinary commits from the queue's head in `commit_ts` order, stopping and
    /// returning the first publishable chunked commit (`ADR-0081`) together with whether any sync
    /// representation, sidecar, or subscription is attached, so the caller drops `CommitGuard`
    /// before streaming batches and flushing frozen memtables without violating lock order
    /// (`MAINTENANCE < COMMIT`) or `CheckedVfs`.
    fn publish_ready_or_chunked(
        &self,
        section: &mut CommitGuard<'_>,
    ) -> Option<(pipeline::Pending, bool)> {
        let mut published = false;
        let mut deferred_chunked = None;
        while section.queue.front().is_some_and(|h| {
            h.record.commit_ts().get() == self.commit.visible_ts.load(Ordering::Acquire) + 1
        }) {
            let Some(pending) =
                pipeline::next_publishable(&mut section.queue, &self.commit.durable_ts)
            else {
                break;
            };
            if pending.chunked.is_some() {
                // Derived indexes (bitmap, JSON bitmap, FTS) apply via `apply_prepared` and do
                // not consume `consumer_batches`; only live commit-stream subscriptions need them.
                let has_consumers = !section.subscriptions.is_empty();
                *self
                    .commit
                    .chunked_publish
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                deferred_chunked = Some((pending, has_consumers));
                break;
            }
            self.publish_one(section, pending);
            published = true;
        }
        pipeline::refresh_pending_sync(&section.queue, &self.commit.lowest_pending_sync);
        if published {
            section.mark(anatomy::CommitPhase::Publish);
        }
        deferred_chunked
    }

    /// Publishes a chunked commit (`ADR-0081`) with `CommitGuard` NOT held during the streaming
    /// authority apply + `flush_oldest` passes, then re-acquires `CommitGuard` to apply
    /// synchronous representations, sidecars, subscriptions, and advance `visible_ts`.
    pub(crate) fn publish_chunked_unlocked(&self, pending: pipeline::Pending, has_consumers: bool) {
        struct ClearChunkedPublish<'a>(&'a EngineInner);
        impl Drop for ClearChunkedPublish<'_> {
            fn drop(&mut self) {
                let mut g = self
                    .0
                    .commit
                    .chunked_publish
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *g = false;
                self.0.commit.chunked_publish.1.notify_all();
            }
        }
        let _clear = ClearChunkedPublish(self);

        let pipeline::Pending {
            tables, chunked, ..
        } = pending;
        let ch = chunked.expect("publish_chunked_unlocked called for non-chunked pending");
        let commit_ts = ch.commit_ts;
        debug_assert_eq!(
            commit_ts.get(),
            self.commit.visible_ts.load(Ordering::Acquire) + 1,
            "published in commit_ts order"
        );
        let _poison = self.poison_on_unwind();
        assert!(
            self.config.test_inject_authority_panic() != Some(commit_ts),
            "injected authority panic"
        );

        // 0. Prepare segmented bitmap, JSON bitmap, and FTS deltas outside `CommitGuard` against
        //    pre-commit state (`commit_ts - 1`) before streaming mutations into the authorities.
        let bitmap_deltas = match self.prepare_chunked_bitmap_deltas(&tables, &ch) {
            Ok(d) => d,
            Err(_) => {
                self.poison();
                return;
            }
        };
        let jbm_deltas = match self.prepare_chunked_json_bitmap_deltas(&tables, &ch) {
            Ok(d) => d,
            Err(_) => {
                self.poison();
                return;
            }
        };
        let fts_deltas = match self.prepare_chunked_fts_deltas(&tables, &ch) {
            Ok(d) => d,
            Err(_) => {
                self.poison();
                return;
            }
        };

        // 1. Stream mutations in bounded batches into each table's LSM authority, flushing frozen
        //    memtables as `spill_only` L0 runs so RAM stays bounded by `memtable_bytes` and
        //    durable `replay_from` does not advance until the final chunk.
        if self.apply_chunked_to_authorities(&tables, &ch).is_err() {
            self.poison();
            return;
        }

        // 2. If any sync representation or subscription is attached, read the consumer
        //    batches BEFORE entering `CommitGuard` so no spill-file disk I/O happens inside the
        //    commit section (`CheckedVfs` invariant).
        let consumer_batches = if has_consumers {
            let max_bytes = ((self.config.lsm.memory_budget as usize) / 2).clamp(1 << 20, 64 << 20);
            match Self::collect_chunked_consumer_batches(&ch, max_bytes) {
                Ok(b) => b,
                Err(_) => {
                    self.poison();
                    return;
                }
            }
        } else {
            Some(Vec::new())
        };

        // 3. Re-acquire the commit section (without `bulk_gate` so a concurrent
        //    `commit_section_under_bulk_gate` waiting on `chunked_publish` cannot deadlock) to
        //    update sync representations, subscriptions, and atomically publish `visible_ts`.
        //    Re-check `has_unprepared_indexes` under `CommitGuard` (matching `commit_traced`):
        //    if a background derived-index build attached an index after Step 0, drop the section
        //    and re-prepare against `commit_ts - 1` before publishing.
        let written_ids: std::collections::BTreeSet<TableId> =
            tables.iter().map(|t| t.id).collect();
        let (mut section, bitmap_deltas, jbm_deltas, fts_deltas) = {
            let mut bitmap_deltas = bitmap_deltas;
            let mut jbm_deltas = jbm_deltas;
            let mut fts_deltas = fts_deltas;
            loop {
                let Some(section) = self.lock_section_mode(false) else {
                    return;
                };
                let need_derived_retry = self
                    .bitmap_segments
                    .has_unprepared_indexes(&written_ids, &bitmap_deltas)
                    || self
                        .json_bitmaps
                        .has_unprepared_indexes(&written_ids, &jbm_deltas)
                    || self.fts.has_unprepared_indexes(&written_ids, &fts_deltas);
                if !need_derived_retry {
                    break (section, bitmap_deltas, jbm_deltas, fts_deltas);
                }
                drop(section);
                bitmap_deltas = match self.prepare_chunked_bitmap_deltas(&tables, &ch) {
                    Ok(d) => d,
                    Err(_) => {
                        self.poison();
                        return;
                    }
                };
                jbm_deltas = match self.prepare_chunked_json_bitmap_deltas(&tables, &ch) {
                    Ok(d) => d,
                    Err(_) => {
                        self.poison();
                        return;
                    }
                };
                fts_deltas = match self.prepare_chunked_fts_deltas(&tables, &ch) {
                    Ok(d) => d,
                    Err(_) => {
                        self.poison();
                        return;
                    }
                };
            }
        };
        section.set_kind(anatomy::SectionKind::Commit);
        let needs_maint = self.finish_chunked_publish(
            &mut section,
            commit_ts,
            consumer_batches,
            bitmap_deltas,
            jbm_deltas,
            fts_deltas,
        );
        if let Some(hold) = ch.wal_hold {
            hold.retain_until_flushed(commit_ts);
        }
        // Leader-drain any newly publishable ordinary commits before releasing `CommitGuard` and
        // waking threads parked in `wait_chunked_publish_done()` (`ADR-0081`).
        let mut drained_ordinary = false;
        while section.queue.front().is_some_and(|h| {
            h.chunked.is_none()
                && h.record.commit_ts().get() == self.commit.visible_ts.load(Ordering::Acquire) + 1
        }) {
            let Some(next) =
                pipeline::next_publishable(&mut section.queue, &self.commit.durable_ts)
            else {
                break;
            };
            self.publish_one(&mut section, next);
            drained_ordinary = true;
        }
        pipeline::refresh_pending_sync(&section.queue, &self.commit.lowest_pending_sync);
        if drained_ordinary {
            section.mark(anatomy::CommitPhase::Publish);
        }
        drop(section);
        if needs_maint {
            self.wake_bitmap_indexes();
        }
    }

    /// Computes signed bitmap index deltas for a chunked commit outside `CommitGuard`, reading
    /// pre-images at `ch.commit_ts - 1` only for touched tables that have live bitmap indexes.
    fn prepare_chunked_bitmap_deltas(
        &self,
        tables: &[std::sync::Arc<Table>],
        ch: &pipeline::PendingChunked,
    ) -> Result<bitmap_segments::PreparedBitmapCommit> {
        let any_indexed = tables
            .iter()
            .any(|t| self.bitmap_segments.has_table_indexes(t.id));
        if !any_indexed {
            return Ok(bitmap_segments::PreparedBitmapCommit::default());
        }
        let prev_ts = Timestamp::new(ch.commit_ts.get().saturating_sub(1));
        let table_map: std::collections::HashMap<TableId, &std::sync::Arc<Table>> =
            tables.iter().map(|t| (t.id, t)).collect();
        let mut prepared_indexes: std::collections::BTreeSet<rizzdb_core::IndexId> = tables
            .iter()
            .flat_map(|t| {
                self.bitmap_segments
                    .indexes_of_table(t.id)
                    .into_iter()
                    .map(|live| live.def.id)
            })
            .collect();
        let mut combined: std::collections::BTreeMap<
            rizzdb_core::IndexId,
            (
                rizzdb_index::segment::delta::BitmapDelta,
                Vec<u64>,
                Vec<u64>,
            ),
        > = std::collections::BTreeMap::new();
        let mut batch: std::collections::BTreeMap<
            (TableId, rizzdb_core::RowId),
            crate::txn::WriteOp,
        > = std::collections::BTreeMap::new();
        const CHUNK: usize = 4_096;
        let commit_ts = ch.commit_ts;

        let flush_batch =
            |batch: &mut std::collections::BTreeMap<
                (TableId, rizzdb_core::RowId),
                crate::txn::WriteOp,
            >,
             prepared_indexes: &mut std::collections::BTreeSet<rizzdb_core::IndexId>,
             combined: &mut std::collections::BTreeMap<
                rizzdb_core::IndexId,
                (
                    rizzdb_index::segment::delta::BitmapDelta,
                    Vec<u64>,
                    Vec<u64>,
                ),
            >|
             -> Result<()> {
                if batch.is_empty() {
                    return Ok(());
                }
                let resolved = crate::blobs::resolve_write_ops_for_cols(
                    batch,
                    |tid| {
                        let mut cols = Vec::new();
                        for live in self.bitmap_segments.indexes_of_table(tid) {
                            cols.extend(live.def.bitmap_positions().iter().map(|p| p.column));
                        }
                        cols.sort();
                        cols.dedup();
                        cols
                    },
                    self.blob_reader.as_ref(),
                )?;
                let prep = self.bitmap_segments.prepare_for_writes(
                    resolved.as_ref().unwrap_or(batch),
                    prev_ts,
                    |tid| {
                        ch.defs
                            .get(&tid)
                            .cloned()
                            .map(std::sync::Arc::new)
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                    |tid| {
                        table_map
                            .get(&tid)
                            .map(|t| t.reader.clone())
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                )?;
                prepared_indexes.extend(prep.prepared_indexes);
                for (idx_id, changes, skips) in prep.by_index {
                    let num_pos = skips.len();
                    let entry = combined.entry(idx_id).or_insert_with(|| {
                        (
                            rizzdb_index::segment::delta::BitmapDelta::empty(num_pos),
                            vec![0u64; num_pos],
                            vec![0u64; num_pos],
                        )
                    });
                    for ch_row in &changes {
                        for p_idx in 0..num_pos {
                            let old_v = ch_row.old_codes.as_ref().map(|v| &v[p_idx]);
                            let new_v = ch_row.new_codes.as_ref().map(|v| &v[p_idx]);
                            if old_v != new_v {
                                entry.2[p_idx] += 1;
                            }
                        }
                    }
                    if !changes.is_empty() {
                        entry.0.apply_batch(commit_ts, &changes);
                    }
                    for (dst, src) in entry.1.iter_mut().zip(skips) {
                        *dst += src;
                    }
                }
                batch.clear();
                Ok(())
            };

        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !self.bitmap_segments.has_table_indexes(t)
                    || matches!(op, crate::txn::WriteOp::Cancelled)
                {
                    continue;
                }
                batch.insert((t, id), op);
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                if !self.bitmap_segments.has_table_indexes(t)
                    || matches!(op, crate::txn::WriteOp::Cancelled)
                {
                    continue;
                }
                batch.insert((t, id), op.clone());
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        }
        flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
        Ok(bitmap_segments::PreparedBitmapCommit {
            prepared_indexes,
            by_index: Vec::new(),
            prebuilt_deltas: combined
                .into_iter()
                .map(|(id, (delta, skips, dirty))| (id, delta, (skips, dirty)))
                .collect(),
        })
    }

    /// Computes signed JSON bitmap index deltas for a chunked commit outside `CommitGuard`,
    /// reading pre-images at `ch.commit_ts - 1` only for touched tables with live JSON bitmaps.
    fn prepare_chunked_json_bitmap_deltas(
        &self,
        tables: &[std::sync::Arc<Table>],
        ch: &pipeline::PendingChunked,
    ) -> Result<json_bitmap::PreparedJsonCommit> {
        let any_indexed = tables
            .iter()
            .any(|t| self.json_bitmaps.has_table_indexes(t.id));
        if !any_indexed {
            return Ok(json_bitmap::PreparedJsonCommit::default());
        }
        let prev_ts = Timestamp::new(ch.commit_ts.get().saturating_sub(1));
        let table_map: std::collections::HashMap<TableId, &std::sync::Arc<Table>> =
            tables.iter().map(|t| (t.id, t)).collect();
        let mut prepared_indexes: std::collections::BTreeSet<rizzdb_core::IndexId> = tables
            .iter()
            .flat_map(|t| {
                self.json_bitmaps
                    .indexes_of(t.id)
                    .into_iter()
                    .map(|ix| ix.def.id)
            })
            .collect();
        let mut combined: std::collections::BTreeMap<
            rizzdb_core::IndexId,
            rizzdb_index::segment::json_bitmap::JsonBitmapDelta,
        > = std::collections::BTreeMap::new();
        let mut batch: std::collections::BTreeMap<
            (TableId, rizzdb_core::RowId),
            crate::txn::WriteOp,
        > = std::collections::BTreeMap::new();
        const CHUNK: usize = 4_096;
        let commit_ts = ch.commit_ts;

        let flush_batch =
            |batch: &mut std::collections::BTreeMap<
                (TableId, rizzdb_core::RowId),
                crate::txn::WriteOp,
            >,
             prepared_indexes: &mut std::collections::BTreeSet<rizzdb_core::IndexId>,
             combined: &mut std::collections::BTreeMap<
                rizzdb_core::IndexId,
                rizzdb_index::segment::json_bitmap::JsonBitmapDelta,
            >|
             -> Result<()> {
                if batch.is_empty() {
                    return Ok(());
                }
                let resolved = crate::blobs::resolve_write_ops_for_cols(
                    batch,
                    |tid| {
                        let mut cols: Vec<_> = self
                            .json_bitmaps
                            .indexes_of(tid)
                            .into_iter()
                            .map(|ix| ix.spec)
                            .collect();
                        cols.sort();
                        cols.dedup();
                        cols
                    },
                    self.blob_reader.as_ref(),
                )?;
                let prep = self.json_bitmaps.prepare_for_writes(
                    resolved.as_ref().unwrap_or(batch),
                    prev_ts,
                    |tid| {
                        ch.defs
                            .get(&tid)
                            .cloned()
                            .map(std::sync::Arc::new)
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                    |tid| {
                        table_map
                            .get(&tid)
                            .map(|t| t.reader.clone())
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                )?;
                prepared_indexes.extend(prep.prepared_indexes);
                for (idx_id, changes, ()) in prep.by_index {
                    let entry = combined.entry(idx_id).or_default();
                    entry.apply_batch(commit_ts, &changes);
                }
                batch.clear();
                Ok(())
            };

        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !self.json_bitmaps.has_table_indexes(t)
                    || matches!(op, crate::txn::WriteOp::Cancelled)
                {
                    continue;
                }
                batch.insert((t, id), op);
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                if !self.json_bitmaps.has_table_indexes(t)
                    || matches!(op, crate::txn::WriteOp::Cancelled)
                {
                    continue;
                }
                batch.insert((t, id), op.clone());
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        }
        flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
        Ok(json_bitmap::PreparedJsonCommit {
            prepared_indexes,
            by_index: Vec::new(),
            prebuilt_deltas: combined.into_iter().map(|(id, d)| (id, d, ())).collect(),
        })
    }

    /// Computes signed FTS index deltas for a chunked commit outside `CommitGuard`,
    /// reading pre-images at `ch.commit_ts - 1` only for touched tables with live FTS indexes.
    fn prepare_chunked_fts_deltas(
        &self,
        tables: &[std::sync::Arc<Table>],
        ch: &pipeline::PendingChunked,
    ) -> Result<fts::PreparedFtsCommit> {
        let any_indexed = tables.iter().any(|t| self.fts.has_table_indexes(t.id));
        if !any_indexed {
            return Ok(fts::PreparedFtsCommit::default());
        }
        let prev_ts = Timestamp::new(ch.commit_ts.get().saturating_sub(1));
        let table_map: std::collections::HashMap<TableId, &std::sync::Arc<Table>> =
            tables.iter().map(|t| (t.id, t)).collect();
        let mut prepared_indexes: std::collections::BTreeSet<rizzdb_core::IndexId> = tables
            .iter()
            .flat_map(|t| self.fts.indexes_of(t.id).into_iter().map(|ix| ix.def.id))
            .collect();
        let mut combined: std::collections::BTreeMap<
            rizzdb_core::IndexId,
            rizzdb_index::segment::fulltext::FtsDelta,
        > = std::collections::BTreeMap::new();
        let mut batch: std::collections::BTreeMap<
            (TableId, rizzdb_core::RowId),
            crate::txn::WriteOp,
        > = std::collections::BTreeMap::new();
        const CHUNK: usize = 4_096;
        let commit_ts = ch.commit_ts;

        let flush_batch =
            |batch: &mut std::collections::BTreeMap<
                (TableId, rizzdb_core::RowId),
                crate::txn::WriteOp,
            >,
             prepared_indexes: &mut std::collections::BTreeSet<rizzdb_core::IndexId>,
             combined: &mut std::collections::BTreeMap<
                rizzdb_core::IndexId,
                rizzdb_index::segment::fulltext::FtsDelta,
            >|
             -> Result<()> {
                if batch.is_empty() {
                    return Ok(());
                }
                let resolved = crate::blobs::resolve_write_ops_for_cols(
                    batch,
                    |tid| {
                        let mut cols = Vec::new();
                        for ix in self.fts.indexes_of(tid) {
                            cols.extend(ix.spec.iter().copied());
                        }
                        cols.sort();
                        cols.dedup();
                        cols
                    },
                    self.blob_reader.as_ref(),
                )?;
                let prep = self.fts.prepare_for_writes(
                    resolved.as_ref().unwrap_or(batch),
                    prev_ts,
                    |tid| {
                        ch.defs
                            .get(&tid)
                            .cloned()
                            .map(std::sync::Arc::new)
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                    |tid| {
                        table_map
                            .get(&tid)
                            .map(|t| t.reader.clone())
                            .ok_or(rizzdb_core::Error::UnknownTable { table: tid })
                    },
                )?;
                prepared_indexes.extend(prep.prepared_indexes);
                for (idx_id, changes, ()) in prep.by_index {
                    let entry = combined.entry(idx_id).or_default();
                    entry.apply_batch(commit_ts, &changes);
                }
                batch.clear();
                Ok(())
            };

        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !self.fts.has_table_indexes(t) || matches!(op, crate::txn::WriteOp::Cancelled) {
                    continue;
                }
                batch.insert((t, id), op);
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                if !self.fts.has_table_indexes(t) || matches!(op, crate::txn::WriteOp::Cancelled) {
                    continue;
                }
                batch.insert((t, id), op.clone());
                if batch.len() >= CHUNK {
                    flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
                }
            }
        }
        flush_batch(&mut batch, &mut prepared_indexes, &mut combined)?;
        Ok(fts::PreparedFtsCommit {
            prepared_indexes,
            by_index: Vec::new(),
            prebuilt_deltas: combined.into_iter().map(|(id, d)| (id, d, ())).collect(),
        })
    }

    /// Reads `ch`'s mutations outside the commit section into one `Record::Commit` for active
    /// commit-stream subscribers (preserving dense-timestamp delivery). Returns `Ok(None)` if the
    /// materialized record would exceed `max_bytes`, signaling `finish_chunked_publish` to cancel
    /// subscribers rather than growing RAM without bound (`ADR-0081`).
    fn collect_chunked_consumer_batches(
        ch: &pipeline::PendingChunked,
        max_bytes: usize,
    ) -> Result<Option<Vec<ConsumerBatch>>> {
        let mut mutations: Vec<rizzdb_log::RowMutation> = Vec::new();
        let mut images: Vec<Option<rizzdb_core::Row>> = Vec::new();
        let mut total_bytes: usize = 0;

        let mut push_consumer =
            |t: TableId, id: rizzdb_core::RowId, op: crate::txn::WriteOp| -> bool {
                if matches!(op, crate::txn::WriteOp::Cancelled) {
                    return true;
                }
                let def = &ch.defs[&t];
                let (m, _, image, _) = crate::txn::commit::build_chunk_mutation(
                    t,
                    id,
                    op,
                    def,
                    &[],
                    &ch.indexes,
                    None,
                    false,
                )
                .expect("build_deltas=false never reads blobs");
                let row_bytes = match &m.op {
                    rizzdb_log::MutationOp::Put(row) => row
                        .values()
                        .iter()
                        .map(rizzdb_core::query_memory::value_bytes)
                        .sum::<usize>(),
                    _ => image.as_ref().map_or(0, |r| {
                        r.values()
                            .iter()
                            .map(rizzdb_core::query_memory::value_bytes)
                            .sum::<usize>()
                    }),
                };
                total_bytes = total_bytes.saturating_add(96 + row_bytes);
                if total_bytes > max_bytes {
                    return false;
                }
                mutations.push(m);
                images.push(image);
                true
            };
        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !push_consumer(t, id, op) {
                    return Ok(None);
                }
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                if !push_consumer(t, id, op.clone()) {
                    return Ok(None);
                }
            }
        }
        if mutations.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let rec = rizzdb_log::Record::Commit(rizzdb_log::CommitRecord {
            commit_ts: ch.commit_ts,
            txn_id: ch.txn_id,
            catalog_version: ch.catalog_version,
            mutations,
        });
        Ok(Some(vec![(rec, images)]))
    }

    /// Streams `ch`'s write set directly into sorted L0 runs per touched LSM table
    /// (`CommitGuard` not held), draining any pre-commit memtable (`< commit_ts`) and installing
    /// each table's single-timestamp L0 runs atomically (`ADR-0081`).
    fn apply_chunked_to_authorities(
        &self,
        tables: &[std::sync::Arc<Table>],
        ch: &pipeline::PendingChunked,
    ) -> Result<()> {
        const APPLY_BATCH_ROWS: usize = 4096;
        let table_map: std::collections::HashMap<TableId, &std::sync::Arc<Table>> =
            tables.iter().map(|t| (t.id, t)).collect();
        let mut cur_table: Option<TableId> = None;
        let mut cur_builder: Option<rizzdb_store::ChunkedL0Builder> = None;
        let mut mutations: Vec<rizzdb_log::RowMutation> = Vec::new();
        let mut prevs: Vec<Option<rizzdb_log::recovery::OwnedPrev>> = Vec::new();
        let mut images: Vec<Option<rizzdb_core::Row>> = Vec::new();
        let mut deltas: Vec<Vec<crate::authority::IndexDelta>> = Vec::new();

        let flush_batch = |table_id: TableId,
                           cur_builder: &mut Option<rizzdb_store::ChunkedL0Builder>,
                           mutations: &mut Vec<rizzdb_log::RowMutation>,
                           prevs: &mut Vec<Option<rizzdb_log::recovery::OwnedPrev>>,
                           images: &mut Vec<Option<rizzdb_core::Row>>,
                           deltas: &mut Vec<Vec<crate::authority::IndexDelta>>|
         -> Result<()> {
            if mutations.is_empty() {
                return Ok(());
            }
            let table = table_map
                .get(&table_id)
                .expect("engine bug: chunked commit table missing handle");
            let applied: Vec<crate::authority::Applied<'_>> = mutations
                .iter()
                .zip(prevs.iter())
                .zip(images.iter())
                .zip(deltas.iter())
                .map(|(((m, p), image), index)| {
                    let prev = p.as_ref().map(|p| crate::authority::Prev {
                        len: p.len,
                        key: p.key.as_ref(),
                    });
                    crate::authority::Applied::new(m, image.as_ref(), prev).with_index(index)
                })
                .collect();
            table.note_mutation(ch.commit_ts);
            if let Some(lsm) = table.storage() {
                let b =
                    cur_builder.get_or_insert_with(|| lsm.begin_chunked_l0(ch.commit_ts, false));
                b.push(&applied, &self.checkpoint.manifest)?;
            } else {
                table.sink.apply(ch.commit_ts, &applied);
            }
            mutations.clear();
            prevs.clear();
            images.clear();
            deltas.clear();
            Ok(())
        };

        let finish_table =
            |cur_builder: &mut Option<rizzdb_store::ChunkedL0Builder>| -> Result<()> {
                if let Some(b) = cur_builder.take() {
                    b.finish(&self.checkpoint.manifest)?;
                    self.reconcile_memory_budget();
                }
                Ok(())
            };

        let mut push_entry =
            |t: TableId, id: rizzdb_core::RowId, op: crate::txn::WriteOp| -> Result<()> {
                if matches!(op, crate::txn::WriteOp::Cancelled) {
                    return Ok(());
                }
                if cur_table.is_some_and(|ct| ct != t) {
                    let prev_t = cur_table.expect("checked Some");
                    flush_batch(
                        prev_t,
                        &mut cur_builder,
                        &mut mutations,
                        &mut prevs,
                        &mut images,
                        &mut deltas,
                    )?;
                    finish_table(&mut cur_builder)?;
                }
                cur_table = Some(t);
                let def = ch
                    .defs
                    .get(&t)
                    .expect("engine bug: chunked commit missing TableDef");
                let ixs = ch.ordered_ixs.get(&t).map_or(&[][..], Vec::as_slice);
                let (m, prev, image, delta) = crate::txn::commit::build_chunk_mutation(
                    t,
                    id,
                    op,
                    def,
                    ixs,
                    &ch.indexes,
                    Some(self.blob_reader.as_ref()),
                    true,
                )?;
                mutations.push(m);
                prevs.push(prev);
                images.push(image);
                deltas.push(delta);
                if mutations.len() >= APPLY_BATCH_ROWS {
                    flush_batch(
                        t,
                        &mut cur_builder,
                        &mut mutations,
                        &mut prevs,
                        &mut images,
                        &mut deltas,
                    )?;
                }
                Ok(())
            };

        if let Some(spilled) = &ch.spilled {
            let mut iter = spilled.merged_iter(&ch.writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                push_entry(t, id, op)?;
            }
        } else {
            for (&(t, id), op) in &ch.writes {
                push_entry(t, id, op.clone())?;
            }
        }
        if let Some(last_t) = cur_table {
            flush_batch(
                last_t,
                &mut cur_builder,
                &mut mutations,
                &mut prevs,
                &mut images,
                &mut deltas,
            )?;
            finish_table(&mut cur_builder)?;
        }
        Ok(())
    }

    /// Completes a chunked commit inside `CommitGuard`: applies pre-read consumer batches
    /// (zero spill-file disk I/O inside the commit section) and publishes `visible_ts`.
    fn finish_chunked_publish(
        &self,
        section: &mut CommitGuard<'_>,
        commit_ts: Timestamp,
        consumer_batches: Option<Vec<(rizzdb_log::Record, Vec<Option<rizzdb_core::Row>>)>>,
        bitmap_deltas: bitmap_segments::PreparedBitmapCommit,
        jbm_deltas: json_bitmap::PreparedJsonCommit,
        fts_deltas: fts::PreparedFtsCommit,
    ) -> bool {
        let mut needs_maint = false;
        let mut retired = Vec::new();
        let mut retired_jbm = Vec::new();
        let mut retired_fts = Vec::new();
        catalog::publish(
            &self.commit.visible_ts,
            commit_ts,
            || {},
            || {
                section.mark(anatomy::CommitPhase::Authority);
                let (r, m) = self
                    .bitmap_segments
                    .apply_prepared(commit_ts, bitmap_deltas);
                retired = r;
                needs_maint |= m;
                let (rj, mj) = self.json_bitmaps.apply_prepared(commit_ts, jbm_deltas);
                retired_jbm = rj;
                needs_maint |= mj;
                let (rf, mf) = self.fts.apply_prepared(commit_ts, fts_deltas);
                retired_fts = rf;
                needs_maint |= mf;
                match &consumer_batches {
                    Some(batches) => {
                        for (rec, images) in batches {
                            section.publish(rec, images);
                        }
                    }
                    None => {
                        // Chunked commit exceeded the consumer batch memory cap: cancel and
                        // disconnect subscribers rather than buffering an unbounded commit in RAM.
                        for sub in section.subscriptions.drain(..) {
                            sub.cancel();
                        }
                    }
                }
                section.mark(anatomy::CommitPhase::SyncApply);
                section.mark(anatomy::CommitPhase::Subscription);
            },
        );
        if !retired.is_empty() {
            section.defer_drop(retired);
        }
        if !retired_jbm.is_empty() {
            section.defer_drop(retired_jbm);
        }
        if !retired_fts.is_empty() {
            section.defer_drop(retired_fts);
        }
        needs_maint
    }

    /// Publishes one sequenced commit: apply to the authorities (an unwind poisons), apply
    /// prepared derived-index deltas, push to the commit stream, and publish `visible_ts`.
    fn publish_one(&self, section: &mut CommitGuard<'_>, pending: pipeline::Pending) {
        debug_assert!(
            pending.chunked.is_none(),
            "chunked commits publish via publish_chunked_unlocked"
        );
        let pipeline::Pending {
            record,
            prevs,
            images,
            deltas,
            bitmap_deltas,
            fts_deltas,
            jbm_deltas,
            tables,
            ..
        } = pending;
        let commit_ts = record.commit_ts();
        debug_assert_eq!(
            commit_ts.get(),
            self.commit.visible_ts.load(Ordering::Acquire) + 1,
            "published in commit_ts order"
        );
        let _poison = self.poison_on_unwind();
        // Touched-only (ADR-0024 decision 3): the tables `prepare` resolved, no catalog lookup.
        let mut needs_maint = false;
        let mut retired = Vec::new();
        let mut retired_jbm = Vec::new();
        let mut retired_fts = Vec::new();
        catalog::publish(
            &self.commit.visible_ts,
            commit_ts,
            || {
                assert!(
                    self.config.test_inject_authority_panic() != Some(commit_ts),
                    "injected authority panic"
                );
                if let Record::Commit(c) = &record {
                    catalog::apply_commit(&tables, c, &prevs, &images, &deltas);
                }
            },
            || {
                section.mark(anatomy::CommitPhase::Authority);
                let has_sync = !bitmap_deltas.is_empty()
                    || !jbm_deltas.is_empty()
                    || !fts_deltas.by_index.is_empty()
                    || !fts_deltas.prebuilt_deltas.is_empty();
                let sync_started = has_sync.then(|| self.config.clock.now());
                let sync_muts: u64 = bitmap_deltas
                    .by_index
                    .iter()
                    .map(|(_, c, _)| c.len() as u64)
                    .sum::<u64>()
                    .saturating_add(
                        jbm_deltas
                            .by_index
                            .iter()
                            .map(|(_, c, _)| c.len() as u64)
                            .sum(),
                    )
                    .saturating_add(
                        fts_deltas
                            .by_index
                            .iter()
                            .map(|(_, c, _)| c.len() as u64)
                            .sum(),
                    );
                let (r, m) = self
                    .bitmap_segments
                    .apply_prepared(commit_ts, bitmap_deltas);
                retired = r;
                needs_maint |= m;
                let (rj, mj) = self.json_bitmaps.apply_prepared(commit_ts, jbm_deltas);
                retired_jbm = rj;
                needs_maint |= mj;
                let (rf, mf) = self.fts.apply_prepared(commit_ts, fts_deltas);
                retired_fts = rf;
                needs_maint |= mf;
                if let Some(t0) = sync_started {
                    let nanos =
                        u64::try_from(self.config.clock.now().saturating_since(t0).as_nanos())
                            .unwrap_or(u64::MAX);
                    self.reps
                        .sync_stats
                        .applies
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.reps
                        .sync_stats
                        .apply_mutations
                        .fetch_add(sync_muts, std::sync::atomic::Ordering::Relaxed);
                    self.reps
                        .sync_stats
                        .apply_nanos
                        .fetch_add(nanos, std::sync::atomic::Ordering::Relaxed);
                }
                section.mark(anatomy::CommitPhase::SyncApply);
                section.publish(&record, &images);
                section.mark(anatomy::CommitPhase::Subscription);
            },
        );
        if !retired.is_empty() {
            section.defer_drop(retired);
        }
        if !retired_jbm.is_empty() {
            section.defer_drop(retired_jbm);
        }
        if !retired_fts.is_empty() {
            section.defer_drop(retired_fts);
        }
        if needs_maint {
            self.wake_bitmap_indexes();
        }
    }

    /// All three segmented derived-index stores as object-safe [`seg_store::DerivedIndexStore`]
    /// trait objects (`ADR-0107`).
    pub(crate) fn derived_stores(&self) -> [&dyn seg_store::DerivedIndexStore; 3] {
        [&self.bitmap_segments, &self.json_bitmaps, &self.fts]
    }

    /// Wakes the maintenance task of every live segmented bitmap, JSON bitmap, and FTS index.
    pub(crate) fn wake_bitmap_indexes(&self) {
        for store in self.derived_stores() {
            for id in store.all_index_ids() {
                self.wake_rep(RepId::Index(id), None);
            }
        }
    }

    /// After a durable append outside the sequence step (DDL, in a drained section): the
    /// sync point, `assigned_ts` and `durable_ts` follow the WAL.
    pub(crate) fn note_durable_append(&self, section: &CommitGuard<'_>, commit_ts: Timestamp) {
        if let Ok(point) = section.durable.sync_point() {
            self.commit.leader.set_point(&self.locks, point);
        }
        self.commit
            .assigned_ts
            .store(commit_ts.get(), Ordering::Release);
        self.commit
            .durable_ts
            .fetch_max(section.durable.synced_through().get(), Ordering::AcqRel);
    }

    /// Step 3 of a commit (ADR-0023 decision 2): waits until `commit_ts` is visible, leading or
    /// following the durability step and publishing what is ready. `false` if the engine was
    /// poisoned before the commit became visible.
    ///
    /// With `times`, adds the time spent in publish steps and in this thread's own leader syncs
    /// to it (measurement only).
    #[allow(clippy::disallowed_methods)] // measurement only
    pub(crate) fn await_visible(
        &self,
        commit_ts: Timestamp,
        times: Option<&std::cell::Cell<(std::time::Duration, std::time::Duration)>>,
    ) -> bool {
        let marks = pipeline::Watermarks {
            visible: &self.commit.visible_ts,
            durable: &self.commit.durable_ts,
            lowest_pending_sync: &self.commit.lowest_pending_sync,
            poisoned: self.close.poison_flag(),
        };
        let measure = self.locks.enabled();
        pipeline::await_visible(
            commit_ts.get(),
            &marks,
            &self.commit.leader,
            &self.locks,
            |point: &rizzdb_log::wal::SyncPoint| {
                let started = measure.then(std::time::Instant::now);
                let synced = point.sync().ok().map(Timestamp::get);
                if let Some(started) = started {
                    let d = started.elapsed();
                    self.commit.anatomy.record_durable_wait(d);
                    if let Some(t) = times {
                        let (p, s) = t.get();
                        t.set((p, s + d));
                    }
                }
                if synced.is_none() {
                    // The guard poisons the flag; the waiters wake when it ends.
                    self.close.poison();
                }
                synced
            },
            || {
                let started = times.map(|_| std::time::Instant::now());
                loop {
                    let Some(mut section) = self.sequence_section() else {
                        return false;
                    };
                    section.set_kind(anatomy::SectionKind::Commit);
                    match self.publish_ready_or_chunked(&mut section) {
                        None => {
                            drop(section);
                            if self.commit.visible_ts.load(Ordering::Acquire) < commit_ts.get() {
                                self.wait_chunked_publish_done();
                            }
                            break;
                        }
                        Some((chunked_pending, has_consumers)) => {
                            drop(section);
                            self.publish_chunked_unlocked(chunked_pending, has_consumers);
                        }
                    }
                }
                if let (Some(t), Some(started)) = (times, started) {
                    let (p, s) = t.get();
                    t.set((p + started.elapsed(), s));
                }
                true
            },
        )
    }

    /// Makes every commit assigned so far durable (ADR-0023 decision 4) and returns
    /// `durable_ts` after the sync: `Async` commits up to it now survive a crash.
    ///
    /// # Errors
    ///
    /// `Poisoned` if the engine was poisoned before; `CommitOutcomeUnknown` if the sync failed
    /// (the engine is then poisoned).
    pub fn sync(&self) -> Result<Timestamp> {
        let target = self.commit.assigned_ts.load(Ordering::Acquire);
        let durable = || Timestamp::new(self.commit.durable_ts.load(Ordering::Acquire));
        if durable().get() >= target {
            return Ok(durable());
        }
        if self.poisoned() {
            return Err(rizzdb_core::Error::Poisoned);
        }
        self.commit.leader.await_durable(
            &self.locks,
            &self.commit.durable_ts,
            self.close.poison_flag(),
            target,
            |point: &rizzdb_log::wal::SyncPoint| point.sync().ok().map(Timestamp::get),
        );
        if durable().get() >= target {
            Ok(durable())
        } else {
            Err(rizzdb_core::Error::CommitOutcomeUnknown)
        }
    }

    /// A clean close: the drain makes every assigned commit durable, then the WAL starts a new
    /// empty segment, so the last group of frames lies in a segment that is not the last one
    /// and admits no tear. A poisoned engine is not sealed (`Poisoned`); after an error the
    /// next open recovers as after a crash.
    fn seal_on_close(&self) -> Result<()> {
        debug_assert!(self.close.is_closed(), "sealed only after the close");
        if self.poisoned() {
            return Err(rizzdb_core::Error::Poisoned);
        }
        let Some(mut section) = self.commit_section() else {
            return Err(rizzdb_core::Error::Poisoned);
        };
        section.durable.seal_wal()
    }

    /// The close (`Engine::close` and `Engine::drop`): the gate's barrier, the compaction jobs
    /// in memory finished, the tasks stopped and an owned pool shut down (no engine lock held
    /// while its workers are joined), the WAL sealed. Returns the first error of the jobs,
    /// then of the seal, then of the background map.
    fn shut_down(&self) -> Result<()> {
        self.close();
        let mut first: Option<rizzdb_core::Error> = None;
        // (2) No step runs any more (the barrier passed): the jobs run on this thread.
        for lsm in self.storage_tables() {
            for tree in lsm.trees() {
                if let Err(e) = lsm.finish_compaction_job(tree, &self.checkpoint.manifest) {
                    first.get_or_insert(e);
                }
            }
        }
        // (3)
        self.stop_tasks();
        if self.tasks.owned_executor
            && let Some(executor) = &self.tasks.executor
        {
            executor.shutdown();
        }
        // (4) Drain any queued commits and seal the WAL first so `close_ts` reflects the true
        // final visible timestamp before flushing remaining derived index deltas to `.seg` files.
        // Never flush potentially inconsistent in-memory deltas when sealing failed or the engine
        // is poisoned.
        let sealed_ok = match self.seal_on_close() {
            Ok(()) => true,
            Err(e) => {
                first.get_or_insert(e);
                false
            }
        };
        if sealed_ok && !self.poisoned() {
            let close_ts = self.visible_ts();
            let version_horizon =
                Timestamp::new(self.snapshots.version_horizon.load(Ordering::Acquire));
            for store in self.derived_stores() {
                if let Err(e) = store.flush_all_for_close(
                    close_ts,
                    self.vfs.as_ref(),
                    &self.checkpoint.manifest,
                    version_horizon,
                ) {
                    first.get_or_insert(e);
                }
            }
        }
        if first.is_none() {
            first = rizzdb_sync::sync::lock(&self.tasks.errors).first_error();
        }
        first.map_or(Ok(()), Err)
    }

    /// Step 1 of the close (`Engine::close`, `Engine::drop`): sets `closed` and passes the storage gate's
    /// barrier, then wakes the waits only a task would end (stalled committers,
    /// `wait_index_ready`, forced queries waiting for a re-attach), which hold no gate, so they
    /// return `Closed`.
    fn close(&self) {
        self.row_locks.close();
        self.close.close();
        self.lsm_env.progress.bump();
    }

    /// Prepares the next preallocated WAL segment if none is ready (outside every lock).
    /// Returns whether it made one; an error is recorded and left to the rollover, which then
    /// creates its segment itself. A storage entry point (nothing after the close).
    pub(crate) fn wal_spare_step(&self) -> bool {
        let Ok(_gate) = self.close.enter() else {
            return false;
        };
        let Some(maker) = &self.commit.wal_spare else {
            return false;
        };
        // I3: a failure is recorded; a call after which no failure counts clears it (one
        // skipped by the backoff does not).
        match maker.make() {
            Ok(made) => {
                self.record_success(TaskName::WalSpare, || maker.failures() == 0);
                made
            }
            Err(e) => {
                self.record_failure(TaskName::WalSpare, e, 0);
                false
            }
        }
    }

    /// The task preparing preallocated WAL segments, with a background executor and
    /// preallocation on.
    fn spawn_wal_spare_task(&self) {
        let (Some(executor), Some(_)) = (&self.tasks.executor, &self.commit.wal_spare) else {
            return;
        };
        let weak = self.tasks.weak.clone();
        spawn_into(
            &self.tasks.storage_tasks,
            StorageTask::WalSpare,
            true,
            || {
                executor.spawn(
                    TaskName::WalSpare,
                    Box::new(move || {
                        weak.upgrade().map_or(executor::Step::Done, |e| {
                            e.guarded_step(TaskName::WalSpare, |seen| {
                                let step = if e.wal_spare_step() {
                                    executor::Step::Progress
                                } else {
                                    executor::Step::Idle
                                };
                                e.note_step(TaskName::WalSpare, step, false, seen);
                                step
                            })
                        })
                    }),
                )
            },
        );
    }

    /// The waker of storage-side task `key`, cloned out of its map (the map's lock is released
    /// before the wake: the pool's lock is a leaf). `None` under `Maintenance::Manual`.
    fn storage_waker(&self, key: StorageTask) -> Option<executor::TaskWaker> {
        self.tasks.executor.as_ref()?;
        self.tasks
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()?
            .get(&key)
            .map(TaskHandle::waker)
    }

    /// Wakes storage-side task `key` for new work (nothing without it), which `Engine::settle`
    /// then waits for ([`EngineInner::note_news`]).
    pub(crate) fn wake_task(&self, key: StorageTask) {
        if let Some(w) = self.storage_waker(key) {
            self.note_news();
            w.wake();
        }
    }

    /// Wakes storage-side task `key` to look again, with no new work (`Engine::settle`).
    pub(crate) fn wake_task_to_look(&self, key: StorageTask) {
        if let Some(w) = self.storage_waker(key) {
            w.wake();
        }
    }

    /// Retries a failing step: wakes task `key` at `at` (the engine's clock), if it is in the
    /// future. Only on the engine's own pool, which reads the engine's clock; another
    /// executor's clock may have another origin, so its tick retries instead.
    pub(crate) fn wake_task_at(&self, key: StorageTask, at: Option<MonoTime>) {
        let Some(at) = at.filter(|t| *t > self.clock().now()) else {
            return;
        };
        if self.tasks.owned_executor
            && let Some(w) = self.storage_waker(key)
        {
            w.wake_at(at);
        }
    }

    /// Wakes representation `rep`'s maintenance task (now, or at `at`).
    pub(crate) fn wake_rep(&self, rep: RepId, at: Option<MonoTime>) {
        if self.tasks.executor.is_none() || (at.is_some() && !self.tasks.owned_executor) {
            return;
        }
        let waker = self
            .tasks
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|m| m.get(&rep).map(TaskHandle::waker));
        match (waker, at) {
            (Some(w), None) => {
                self.note_news();
                w.wake();
            }
            (Some(w), Some(t)) if t > self.clock().now() => w.wake_at(t),
            _ => {}
        }
    }

    /// Wakes representation `rep`'s maintenance task to look again, with no new work
    /// (`Engine::settle`).
    pub(crate) fn wake_rep_to_look(&self, rep: RepId) {
        let waker = self
            .tasks
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|m| m.get(&rep).map(TaskHandle::waker));
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// Wakes the storage task of every LSM table that has new storage work since its last step
    /// (a freeze, an install: [`table::LsmStorage::take_news`]); one atomic load per table
    /// without. Called with no lock held, after a checkpoint, a DDL statement or a build step
    /// (which freeze and install outside the table's own task).
    pub(crate) fn wake_storage_news(&self) {
        if self.tasks.executor.is_none() {
            return;
        }
        for lsm in self.storage_tables() {
            if lsm.take_news() {
                self.wake_task(StorageTask::Table(lsm.table()));
            }
        }
    }

    /// Wakes background tasks after a commit published, with no lock held: wakes the storage
    /// task of each written table whose memtable was frozen (by this or an earlier publish),
    /// the checkpoint task once the WAL appended since the last capture crossed
    /// `checkpoint_wal_bytes`, and the spare task once a rollover took the spare. Atomic loads
    /// when nothing is due.
    pub(crate) fn wake_after_commit(&self, written: &[table::LsmStorage]) {
        if self.tasks.executor.is_none() {
            return;
        }
        for lsm in written {
            if lsm.take_news() {
                self.wake_task(StorageTask::Table(lsm.table()));
            }
        }
        if self.checkpoint_volume_due()
            && !self.tasks.checkpoint_woken.load(Ordering::Acquire)
            && !self.tasks.checkpoint_woken.swap(true, Ordering::AcqRel)
        {
            self.wake_task(StorageTask::Checkpoint);
        }
        if let Some(maker) = &self.commit.wal_spare {
            let used = maker.spares_used();
            if used != self.tasks.spares_seen.load(Ordering::Relaxed) {
                self.tasks.spares_seen.store(used, Ordering::Relaxed);
                self.wake_task(StorageTask::WalSpare);
            }
        }
    }

    /// Rollovers that used a prepared spare segment (measurement; takes the commit mutex
    /// without draining). `None` if it is poisoned.
    pub fn wal_spares_used(&self) -> Option<u64> {
        Some(self.sequence_section()?.durable.wal_spares_used())
    }

    /// The highest commit timestamp handed out and appended to the WAL (ADR-0023 decision 1).
    pub fn assigned_ts(&self) -> Timestamp {
        Timestamp::new(self.commit.assigned_ts.load(Ordering::Acquire))
    }

    /// Every commit at or below it is durable in the WAL (ADR-0023 decision 1; monotonic).
    pub fn durable_ts(&self) -> Timestamp {
        Timestamp::new(self.commit.durable_ts.load(Ordering::Acquire))
    }

    /// The commit section for a maintenance install (through
    /// [`EngineInner::maintenance_section`]): marks it in `SyncStats::maintenance_holds` while
    /// held, so committers' waits behind it are attributed to maintenance (latency run).
    /// `None` if the mutex is poisoned.
    fn install_section(&self) -> Option<CommitGuard<'_>> {
        let mut section = self.commit_section()?;
        section.set_kind(anatomy::SectionKind::Maintenance);
        let holds = &self.reps.sync_stats.maintenance_holds;
        holds.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        section.maintenance = Some(holds);
        Some(section)
    }

    /// While a maintenance install waits for the commit mutex, waits for it up to
    /// `maintenance_priority_wait` (clock seam), then returns regardless (ADR-0016 amendment
    /// 10; ADR-0023 decision 7 keeps it).
    fn priority_gate_wait(&self) {
        if self
            .commit
            .maintenance_waiting
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
        {
            self.reps
                .sync_stats
                .priority_waits
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let deadline = self
                .clock()
                .now()
                .saturating_add(self.config.maintenance_priority_wait);
            let (mutex, condvar) = &self.commit.priority_gate;
            let mut guard = mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while self
                .commit
                .maintenance_waiting
                .load(std::sync::atomic::Ordering::Acquire)
                > 0
            {
                let now = self.clock().now();
                if now >= deadline {
                    break;
                }
                guard = condvar
                    .wait_timeout(guard, deadline.saturating_since(now))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
        }
    }

    /// The commit section for a DDL committer: the maintenance priority gate, then the
    /// draining acquisition. `None` if the mutex is poisoned (or the drain could not finish).
    pub(crate) fn committer_section(&self) -> Option<CommitGuard<'_>> {
        self.priority_gate_wait();
        if !self.locks.enabled() {
            return self.commit_section();
        }
        self.timed_committer_section(true)
    }

    /// The commit section for a transaction's sequence step: the maintenance priority gate,
    /// then the non-draining acquisition. `None` if the mutex is poisoned.
    pub(crate) fn txn_section(&self) -> Option<CommitGuard<'_>> {
        self.priority_gate_wait();
        if !self.locks.enabled() {
            return self.sequence_section();
        }
        self.timed_committer_section(false)
    }

    /// The committer's section (`drain`: [`EngineInner::commit_section`], else
    /// [`EngineInner::sequence_section`]), recording its wait for the commit mutex, and
    /// separately the waits that overlapped a maintenance install's section
    /// (`maintenance_holds` odd before the wait, or changed during it; measurement only).
    #[allow(clippy::disallowed_methods)] // measurement only
    fn timed_committer_section(&self, drain: bool) -> Option<CommitGuard<'_>> {
        let holds = &self.reps.sync_stats.maintenance_holds;
        let before = holds.load(std::sync::atomic::Ordering::Acquire);
        let started = std::time::Instant::now();
        let section = if drain {
            self.commit_section()
        } else {
            self.sequence_section()
        };
        let wait = started.elapsed();
        let after = holds.load(std::sync::atomic::Ordering::Acquire);
        self.reps.sync_stats.commit_waits.record_wait(wait);
        if before % 2 == 1 || after != before {
            self.reps.sync_stats.maintenance_waits.record_wait(wait);
        }
        section
    }

    /// The commit section for a maintenance install (the handover's subscription and attach,
    /// a memtable run-merge install or freeze, an index prune install, a checkpoint capture):
    /// signals committers to let it pass, takes the mutex, then wakes them. `None` if the mutex
    /// is poisoned.
    pub(crate) fn maintenance_section(&self) -> Option<CommitGuard<'_>> {
        self.commit
            .maintenance_waiting
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let section = self.install_section();
        self.commit
            .maintenance_waiting
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        self.notify_priority_gate();
        section
    }

    /// Wakes committers waiting for a maintenance install (also the `SimClock` test hook).
    pub(crate) fn notify_priority_gate(&self) {
        let _guard = self
            .commit
            .priority_gate
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.commit.priority_gate.1.notify_all();
    }

    /// The batch size of bounded operations (`TestHooks::work_batch`).
    pub(crate) fn work_batch(&self) -> usize {
        self.config.test_work_batch().max(1)
    }

    /// The most rows of a stream batch (`EngineConfig::stream_batch_rows`).
    pub(crate) fn stream_batch_rows(&self) -> usize {
        self.config.stream_batch_rows.max(1)
    }

    /// The freeze and capture point of a **drained** section: `visible_ts`, which equals
    /// `assigned_ts` there (debug-asserted), so no sequenced commit is above it unpublished.
    /// The section guard is the witness that the caller holds the section.
    pub(crate) fn drained_visible_ts(&self, section: &CommitGuard<'_>) -> Timestamp {
        let visible = self.visible_ts();
        debug_assert!(
            section.queue.is_empty() && visible == self.assigned_ts(),
            "engine bug: a freeze point taken in a section that is not drained"
        );
        visible
    }

    /// Debug builds: a read of table storage outside a `Txn` happens at a snapshot at or below
    /// `visible_ts` (the coverage upper bound).
    pub(crate) fn debug_assert_readable(&self, ts: Timestamp) {
        debug_assert!(
            ts <= self.visible_ts(),
            "engine bug: a read at {ts} above visible_ts"
        );
    }

    /// The last published commit timestamp.
    pub fn visible_ts(&self) -> Timestamp {
        Timestamp::new(self.commit.visible_ts.load(Ordering::Acquire))
    }

    /// Whether a commit failure poisoned the engine.
    pub fn poisoned(&self) -> bool {
        self.close.is_poisoned() || self.commit.section.is_poisoned()
    }

    /// The engine's clock (ADR-0017 clock seam).
    pub(crate) fn clock(&self) -> &dyn Clock {
        &*self.config.clock
    }

    /// A table, if it exists (one catalog snapshot load).
    pub(crate) fn table(&self, table: TableId) -> Option<std::sync::Arc<Table>> {
        self.catalog_snapshot().tables.get(&table).cloned()
    }

    /// Every table (one catalog snapshot load).
    pub(crate) fn tables(&self) -> Vec<std::sync::Arc<Table>> {
        self.catalog_snapshot().tables.values().cloned().collect()
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used, clippy::disallowed_methods)] // ADR-0011: a real thread holds the lock
#[path = "lib_tests.rs"]
mod tests;
