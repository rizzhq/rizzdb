//! Transactions for RizzDB (ADR-0003, ADR-0005, ADR-0006, ADR-0013, ADR-0024): the per-table authorities behind
//! the [`TableReader`], [`ApplySink`], [`DurableComponent`] and [`Gc`] traits, the serialized
//! commit section on top of the durable layer, snapshot pins and version GC.
//!
//! Locks (Phase 2 spec, "Locks"; Phase 8 spec, "Catalog and tables"; Phase 13a spec, "Lock
//! order"): checkpoint-run mutex → GC mutex → maintenance mutexes → commit mutex →
//! manifest mutex → authority lock → root cells → leaves (registry, subscription queues), as
//! ranks checked in debug builds ([`locks::rank`]); the manifest mutex is never taken with a
//! commit, store or authority lock held. An authority lock is never held together with an
//! index lock; the pin keeps `read_ts` readable.

mod accessors;
pub mod anatomy;
pub mod authority;
mod backup;
mod batch_stream;
mod build;
mod catalog;
mod checked_vfs;
mod checkpoint_capture;
mod chunked;
pub mod clock;
mod close;
#[cfg(feature = "testing")]
mod columnar;
mod config;
mod conflict;
mod ddl;
mod events;
mod executor;
mod facets;
pub mod fts;
mod handover;
mod index;
pub mod json_bitmap;
pub mod locks;
#[cfg(all(test, loom))]
mod loom_read_guard;
mod lsm;
mod lsm_control;
mod maintenance;
mod open;
mod ordered;
mod pipeline;
mod recovery;
mod reference;
pub mod registry;
pub mod repr;
mod retention;
mod settle;
mod stats;
mod storage;
mod table;
#[cfg(feature = "testing")]
pub mod testing;
mod txn;

#[cfg(feature = "testing")]
pub(crate) use accessors::EngineSource;
pub use accessors::{RepresentationBytes, Session};
#[cfg(feature = "testing")]
pub use backup::{BackupHook, BackupPoint};
pub use backup::{BackupOptions, BackupReport};
pub use batch_stream::BatchStream;
pub use build::IndexBuildState;
pub use catalog::{GcStats, PruneStep};
#[cfg(feature = "testing")]
pub(crate) use checkpoint_capture::CaptureProbeCell;
#[cfg(feature = "testing")]
pub use checkpoint_capture::{CaptureProbe, CheckpointHook};
pub(crate) use checkpoint_capture::{CapturedTable, CheckpointCapture, write_and_install};
pub use clock::{Clock, MonoTime, SimClock, SystemClock};
#[cfg(feature = "testing")]
pub use config::TestHooks;
pub use config::{EngineConfig, Maintenance, PinPolicy, RetentionBudget, WalPreallocation};
pub use events::{BackgroundError, Event, EventSink, StderrSink};
#[cfg(feature = "testing")]
pub use executor::SeededExecutor;
pub use executor::{DEFAULT_TICK, Executor, PoolStats, Step, TaskHandle, TaskName, WorkerPool};
pub use fts::{FtsHits, FtsStats};
pub use index::IndexStats;
pub use json_bitmap::{JsonBitmapPred, JsonFacetResult};
pub use locks::{LockClass, LockStatsSnapshot};
pub use lsm::{LSM_TINY_VAR, LsmConfig, LsmStatus, RowStorage, STORAGE_VAR, lsm_tiny};
pub use ordered::{IndexEntries, thread_ordered_entries_asked};
pub use pipeline::Durability;
pub use registry::{
    Horizons, MaintenancePurpose, PinAge, PinAges, PinKind, Revocation, SnapshotPin,
    SnapshotRegistry,
};
pub use repr::RepId;
pub(crate) use retention::RetentionCounters;
pub use retention::RetentionStats;
pub use rizzdb_base::locks::WaitHistogram;
pub use rizzdb_base::stream::{Published, Subscription};
pub use rizzdb_index::RoaringBitmap;
pub use rizzdb_index::facets::{
    BitmapScan, Estimate, FacetCounts, FacetRequest, FacetSelect, IndexColumn,
};
pub use rizzdb_index::fts::{FtsIndex, FtsSearchResult, tokenize as fts_tokenize};
pub use rizzdb_index::json_bitmap::{JsonBitmapIndex, JsonBitmapStats};
pub use rizzdb_index::ordered::IndexKeep;
pub use rizzdb_index::pbitmap::Candidates;
pub use rizzdb_index::rep::Lifecycle;
/// The lifecycle of a synchronous representation: the same type as [`Lifecycle`] (kept for
/// callers of Phase 11 item 7).
pub use rizzdb_index::rep::Lifecycle as SyncLifecycle;
pub use rizzdb_index::sync_rep::SyncStats;
pub use rizzdb_lsm::scan_stats::{ScanStats, capture_scan_stats};
pub use stats::{BlockCacheMetrics, EngineMetrics, IndexMetrics};
pub use storage::LsmStats;
#[cfg(feature = "testing")]
pub use table::SinkCalls;
pub(crate) use table::Table;
pub use table::{
    ApplySink, ChunkedRead, DurableComponent, Fetched, Gc, Projection, ReadChunk, RowIdRange,
    TableProbe, TableReader,
};
pub use txn::{CommitTrace, OwnedTxn, ProjectedRow, ReadTxn, Txn, TxnKind};

use rizzdb_core::{Result, TableId, Timestamp};
use rizzdb_log::{CatalogHistory, Checkpointer, Durable, Record, RecoveryReport, Vfs};
pub use rizzdb_log::{InvalidRecordPolicy, Truncation};

/// Whether this build has the `testing` feature (Phase 29a, criterion 4): test hooks, probes,
/// oracles and the columnar test authority are compiled in, and the environment switches
/// [`STORAGE_VAR`] and [`LSM_TINY_VAR`] are read. A measurement reports it (`testing: on|off`).
pub const BUILT_WITH_TESTING: bool = cfg!(feature = "testing");

use crate::catalog::CatalogSnapshot;
use rizzdb_base::sync::{Arc, AtomicBool, AtomicU64, Ordering};

pub(crate) struct CommitSection {
    /// The WAL writer and the row-free meta state (Phase 10 item 6b: no row mirror).
    pub durable: Durable,
    /// The recent-change table commit validation reads (ADR-0017); empty after recovery.
    pub conflicts: conflict::ConflictTable,
    /// Commit-stream subscriptions; pushed to inside the commit section (Phase 4, ADR-0003).
    pub subscriptions: Vec<std::sync::Arc<Subscription>>,
    /// Writers of attached synchronous representations (Phase 11 spec, "Single-writer rule").
    pub sync: rizzdb_index::sync_rep::SyncReps,
    /// The catalog history (Phase 13a, review 13a-10): extended by every DDL commit after its
    /// WAL write (`Arc::make_mut`); a checkpoint's capture clones the `Arc`. A DDL commit while
    /// a checkpoint still holds the captured `Arc` deep-copies the history inside the commit
    /// section: O(DDL records), bounded by the catalog's size, not by rows (accepted for P1,
    /// code review of item 5a; an append-only shared form is a later optimization if DDL
    /// volume grows). Otherwise the push is in place.
    pub history: std::sync::Arc<CatalogHistory>,
    /// The publish queue (Phase 20, ADR-0023 decision 2): commits sequenced (appended, keys
    /// recorded, `assigned_ts` advanced) and not yet published, in `commit_ts` order. Whoever
    /// holds the section publishes its publishable head (flat combining); a draining
    /// acquisition publishes all of it.
    pub queue: std::collections::VecDeque<pipeline::Pending>,
    /// The section's copy of the catalog snapshot (Phase 21 spec, "Catalog snapshot"): equal
    /// to the engine's cell; replaced by DDL before the cell. The publish step and the sequence
    /// step's schema check read it, never the transaction's own snapshot.
    pub catalog: Arc<CatalogSnapshot>,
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
}

impl CommitSection {
    /// Pushes a published record to every subscription; a full queue disconnects it.
    pub fn publish(&mut self, record: &Record, images: &[Option<rizzdb_core::Row>]) {
        rizzdb_base::stream::publish_to(&mut self.subscriptions, record, images);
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
/// dropped, outside the commit mutex (Phase 11 spec, `SyncReps::retired`).
pub(crate) struct CommitGuard<'a> {
    /// Always `Some` until dropped.
    timed: Option<rizzdb_base::locks::Timed<'a, std::sync::MutexGuard<'a, CommitSection>>>,
    flag: Option<rizzdb_base::locks::SectionGuard>,
    /// `SyncStats::maintenance_holds` when a maintenance install holds the section: made even
    /// again before the mutex is released.
    maintenance: Option<&'a std::sync::atomic::AtomicU64>,
    /// The hold's anatomy while lock statistics are on (Phase 13b item 2a), ended just before
    /// the release and recorded into the engine's counters just after it.
    anatomy: Option<(anatomy::Recorder, &'a anatomy::AnatomyStats)>,
    /// Shared read lock held while in the commit section so direct-run bulk loads can install
    /// a manifest edit atomically without racing commits (dropped after the commit mutex).
    _bulk: Option<std::sync::RwLockReadGuard<'a, ()>>,
}

impl CommitGuard<'_> {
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
        let retired = self.timed.as_mut().map(|t| t.sync.take_retired());
        if let Some(holds) = self.maintenance.take() {
            holds.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        // The hold ends here (its clock read before the release); it is recorded after the
        // release, so the recording is not part of the section (L1).
        let anatomy = self
            .anatomy
            .take()
            .map(|(recorder, stats)| (recorder.finish(), stats));
        drop(self.timed.take());
        drop(self.flag.take());
        if let Some((anatomy, stats)) = anatomy {
            stats.record(&anatomy);
        }
        drop(retired);
    }
}

/// A handle to the transactional engine. Background tasks hold a weak reference to the shared
/// state; closing the handle ([`Engine::close`], or dropping it) closes the engine (Phase 26,
/// ADR-0039 decision 3; Phase 30b, ADR-0042 decision 6), while [`Session`]s and their
/// transactions may keep the shared state alive.
pub struct Engine {
    inner: std::sync::Arc<EngineInner>,
    /// `Engine::close` ran: the drop closes nothing.
    closed: bool,
}

impl Drop for Engine {
    /// The close without [`Engine::close`]: the same steps, and its result goes to the event
    /// sink as [`Event::Closed`] instead of to a caller.
    fn drop(&mut self) {
        if self.closed {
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
    /// Wraps the inner state (which keeps a weak reference to itself for the tasks it spawns)
    /// and spawns one maintenance task per existing representation (Phase 10 spec, F4).
    fn start(mut inner: EngineInner, dir_lock: Box<dyn rizzdb_log::VfsLock>) -> Self {
        inner.dir_lock = Some(dir_lock);
        let inner = std::sync::Arc::new_cyclic(|weak: &std::sync::Weak<EngineInner>| {
            inner.tasks.weak = weak.clone();
            // Phase 30b: a move of the engine's clock wakes coverage waits, so they re-read the
            // clock (`wait_until_covered`).
            let engine = weak.clone();
            let wake: std::sync::Arc<dyn Fn() + Send + Sync> = std::sync::Arc::new(move || {
                if let Some(e) = engine.upgrade() {
                    for shared in e.index_states() {
                        shared.rep.control().notify();
                    }
                }
            });
            inner
                .config
                .clock
                .on_advance(std::sync::Arc::downgrade(&wake));
            inner.tasks.coverage_clock_wake = Some(wake);
            inner
        });
        // Phase 20: an LSM flush makes its memtable's `freeze_ts` durable before it installs.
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
        for rep in inner.rep_ids() {
            inner.spawn_task(rep);
        }
        inner.spawn_wal_spare_task();
        inner.spawn_gc_task();
        // After recovery's re-persist (review 13b-3.2): one storage task per LSM table.
        for storage in inner.storage_tables() {
            inner.spawn_storage_task(storage.table());
        }
        // Phase 23: the builds of indexes recovery left neither ready nor dropped.
        inner.start_index_builds();
        Self {
            inner,
            closed: false,
        }
    }

    /// Closes the engine (Phase 30b, ADR-0042 decision 6; spec "Close"): (1) stops new work
    /// and waits for every step in flight (the storage gate's barrier, Phase 26); (2) runs
    /// each compaction job in memory to its install (one job per tree, not the backlog); (3)
    /// stops the tasks and shuts an owned pool down, holding no engine lock; (4) seals the WAL
    /// in the commit section: every assigned commit is durable and the last frames lie in a
    /// segment that is not the last one. Afterwards no task runs and no compaction job is in
    /// memory (I4). Sessions and transactions alive after it get `Closed` at `begin*` and at
    /// commit; the directory lock is released with the last of them. Dropping the engine
    /// without `close` runs the same steps and sends the result to the event sink.
    ///
    /// # Errors
    ///
    /// The first of: a compaction job's error from step 2, the seal's error from step 4
    /// (`Poisoned` for a poisoned engine, which is not sealed), and the first unresolved
    /// background failure ([`EngineInner::background_errors`]). The engine is closed in every
    /// case; a next open recovers as after a crash where the seal failed.
    pub fn close(mut self) -> Result<()> {
        self.closed = true;
        self.inner.shut_down()
    }

    /// A handle for owned transactions (Phase 26, ADR-0039 decision 2): it does not borrow
    /// the engine, and its transactions are `Send + 'static`.
    pub fn session(&self) -> Session {
        Session::new(self.inner.clone())
    }

    /// Creates a database in an empty directory. The directory's lock is taken first
    /// (Phase 26, ADR-0038), before any other file operation. The directory's own entry is
    /// durable when `vfs` created it: `StdVfs::new` syncs the parent of each directory it
    /// creates (Phase 30a item 3).
    ///
    /// # Errors
    ///
    /// `DatabaseLocked` while another engine holds the directory (in this process or
    /// another); `DatabaseExists` (a directory that holds a database, a manifest of an older
    /// format among them); `DirectoryNotEmpty` naming a file that is not a leftover of an
    /// interrupted `create`, or a sub-directory or link (Phase 30a item 2: nothing is removed
    /// then); `UnsupportedFormat`
    /// for a manifest of a newer format and `Unsupported` for a newer binary's manifest; the
    /// bootstrap's I/O errors.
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
        let env =
            lsm::LsmEnv::with_engine(vfs.clone(), checkpointer.retire_queue(), &config, counters);
        Ok(Self::start(
            EngineInner::from_parts(
                durable,
                checkpointer,
                std::sync::Arc::default(),
                std::collections::BTreeMap::new(),
                locks,
                config,
                vfs,
                env,
                rizzdb_index::recovery::Recovered::default(),
            ),
            dir_lock,
        ))
    }

    /// Opens and recovers a database (Phase 13a spec, "Recovery v2"): every table's authority
    /// is opened from its manifest component (rows streamed from its file), the WAL is replayed
    /// into the authorities (validated against them at `commit_ts − 1`, with
    /// `config.durable.invalid_record` deciding what a failing record does), and the recovered
    /// state is re-persisted through the engine checkpoint if anything was replayed. The engine
    /// keeps no second copy of the rows.
    ///
    /// # Errors
    ///
    /// - `DatabaseLocked` while another engine holds the directory (the lock is taken before
    ///   any other file operation; Phase 26, ADR-0038);
    /// - `Unsupported` naming the bound for an invalid `config.lsm` group bound
    ///   ([`LsmConfig::validate`]), before recovery reads a file;
    /// - the errors of `rizzdb_log::recovery::{plan, replay, finish}`: among them
    ///   `ManifestMissing` and `NotADatabase`; `UnsupportedFormat` naming the file for a
    ///   manifest, a WAL segment the replay must read or a record payload of another format,
    ///   older or newer (Phase 29a; a manifest's and a segment's before recovery writes
    ///   anything, a payload's met during replay, after the pre-replay lease extension);
    ///   `Unsupported` for a newer binary's manifest entries, and for a truncated or torn-tail
    ///   recovery whose current manifest is not durable at the recovered state (Phase 30a
    ///   item 4);
    /// - `CheckpointCorrupted` for a component file that is not what its manifest recorded,
    ///   or for a table whose component kind (full-state or LSM) does not match its storage;
    /// - `StorageCorrupted` naming the run for an LSM component whose run fails its checks;
    /// - `Unsupported` for a table stored as an LSM tree (its component, or its definition)
    ///   when `config.row_storage` is [`RowStorage::Reference`]; under `RowStorage::Lsm` an
    ///   LSM component is opened;
    /// - the re-persist checkpoint's errors.
    pub fn open(vfs: std::sync::Arc<dyn Vfs>, mut config: EngineConfig) -> Result<Self> {
        let dir_lock = vfs.lock()?;
        config.lsm.validate()?;
        config.resolve_preallocation(vfs.as_ref());
        let engine = Self::start(recovery::open(vfs, config)?, dir_lock);
        engine.inner.load_or_rebuild_fts()?;
        engine.inner.load_or_rebuild_json_bitmaps()?;
        Ok(engine)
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
    pub(crate) poisoned: AtomicBool,
    /// The snapshot registry, the GC horizons and mutex, the transaction ids (`Snapshots`).
    pub(crate) snapshots: Snapshots,
    /// The catalog and every table's authority (Phase 8: a catalog lock, not held across row
    /// work).
    pub(crate) catalog: rizzdb_base::cell::RootCell<CatalogSnapshot>,
    /// Lock wait and hold statistics (ADR-0019), shared with authorities, the registry and
    /// subscriptions.
    pub(crate) locks: std::sync::Arc<locks::LockStats>,
    /// What the recovery that opened the engine found and did (default after `create`).
    recovery: RecoveryReport,
    /// What the LSM authorities share (directory, retire queue, block cache).
    pub(crate) lsm_env: std::sync::Arc<lsm::LsmEnv>,
    /// Phase 23: the ordered-index builds (`IndexBuilds`).
    builds: IndexBuilds,
    /// Phase 58: engine-managed persistent full-text search indexes (`FtsStore`).
    pub(crate) fts: fts::FtsStore,
    /// Engine-managed persistent dynamic JSON path bitmap indexes (`ADR-0049`).
    pub(crate) json_bitmaps: json_bitmap::JsonBitmapStore,
    /// The close's `closed` flag and storage gate (Phase 26, ADR-0039 decision 3;
    /// `crate::close`).
    pub(crate) close: close::CloseState,
    /// The directory's lock (Phase 26, ADR-0038 and ADR-0039 decision 4), taken before any other
    /// file operation of `create`/`open` and set by `Engine::start` (`None` only before it).
    /// Declared last, so it is released after every other field, when the last `Engine`,
    /// session or transaction drops: another process cannot open the directory while a stale
    /// transaction still reads its files.
    dir_lock: Option<Box<dyn rizzdb_log::VfsLock>>,
}

/// [`EngineInner`]'s commit section and commit pipeline: the timestamps, the durability leader,
/// the WAL's spare segment and appended-bytes counter, the maintenance priority gate and the
/// section's statistics (Phase 29c, criterion 7).
struct CommitPipeline {
    /// Commit-section anatomy (Phase 13b item 2a; recorded with lock statistics on).
    anatomy: anatomy::AnatomyStats,
    /// The slowest commits per window (Phase 20 item 4; recorded with lock statistics on).
    pub(crate) commit_times: anatomy::CommitTimes,
    /// Maintenance installs waiting for the commit mutex (maintenance priority, ADR-0016
    /// amendment 10); committers wait on `priority_gate` while it is nonzero.
    pub(crate) maintenance_waiting: std::sync::atomic::AtomicUsize,
    /// Notified when a waiting maintenance install got the commit mutex.
    priority_gate: (std::sync::Mutex<()>, std::sync::Condvar),
    /// Shared by commit sections; held exclusively only while a direct-run bulk load installs its
    /// manifest edit and advances the commit watermarks atomically.
    pub(crate) bulk_gate: std::sync::RwLock<()>,
    /// The commit section; a plain std mutex (not modelled by loom).
    pub(crate) section: std::sync::Mutex<CommitSection>,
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
    /// written in the commit section, read by committers outside it (review 2 finding 6).
    pub(crate) lowest_pending_sync: AtomicU64,
    /// Prepares the next preallocated WAL segment outside the commit section (`None` without
    /// preallocation; Phase 20 item 4): a background task, or `maintain_storage`.
    pub(crate) wal_spare: Option<rizzdb_log::wal::SpareMaker>,
    /// The durability leader and the sync-point cell (`LockClass::Durability`).
    pub(crate) leader: pipeline::DurabilityLeader<rizzdb_log::wal::SyncPoint>,
    /// The WAL's appended-bytes counter (`Durable::appended_counter`).
    pub(crate) wal_appended: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Phase 30b: the WAL's segment list (`Durable::wal_segment_list`; WAL retained).
    pub(crate) wal_segments: rizzdb_log::wal::SegmentList,
}

/// [`EngineInner`]'s representations (Phase 29c, criterion 7).
struct Representations {
    /// Per representation, the maintenance mutex (`try_lock`): a task and a caller of
    /// `maintain()` never maintain the same representation at once; the only structural
    /// setter of index bits holds it.
    maintenance:
        std::sync::Mutex<std::collections::BTreeMap<RepId, std::sync::Arc<std::sync::Mutex<()>>>>,
    /// Bitmap indexes (map lock is a leaf).
    pub(crate) indexes: index::Indexes,
    /// Run-wide index counters (shared with the index writers).
    pub(crate) index_stats: std::sync::Arc<IndexStats>,
    /// Run-wide counters of the synchronous framework (Phase 11).
    pub(crate) sync_stats: std::sync::Arc<SyncStats>,
}

/// [`EngineInner`]'s snapshots, GC and retention (Phase 29c, criterion 7).
struct Snapshots {
    /// The highest conflict horizon GC published; commits prune the recent-change table up to
    /// it (ADR-0017). GC never takes the commit mutex.
    pub(crate) conflict_horizon: AtomicU64,
    /// The version horizon GC last pruned the authorities at (`fetch_max` after the prune,
    /// Release); representation tasks load it fresh for their own prunes (Phase 11 spec, GC).
    pub(crate) version_horizon: AtomicU64,
    pub(crate) registry: Arc<SnapshotRegistry>,
    /// Serializes `gc()` (lock order: GC mutex, then one registry, authority or
    /// index lock at a time).
    gc: std::sync::Mutex<()>,
    retention: RetentionCounters,
    next_txn_id: AtomicU64,
}

/// [`EngineInner`]'s checkpoint state (Phase 29c, criterion 7).
struct Checkpoints {
    /// The checkpoint-run mutex (rank 1, Phase 13a spec, "Engine checkpoint"): serializes
    /// `checkpoint()` calls for their whole duration; taken by nothing else. Checkpoints read
    /// rows from a maintenance pin outside the commit section (Phase 10 spec).
    checkpoint_run: std::sync::Mutex<()>,
    /// The manifest mutex (rank 6; ADR-0012's single writer of manifests): held for id
    /// allocation, an install and cleanup, never while a commit, store or authority lock is
    /// held; the commit section never takes it.
    manifest: std::sync::Mutex<Checkpointer>,
    /// `wal_appended` at the last checkpoint capture (the checkpoint task's WAL-volume rule).
    pub(crate) checkpoint_wal_mark: std::sync::atomic::AtomicU64,
    /// Steps of the last checkpoint capture (tables + representations; work-bound test).
    #[cfg(feature = "testing")]
    capture_steps: std::sync::atomic::AtomicU64,
}

/// [`EngineInner`]'s executor and background tasks (Phase 29c, criterion 7).
struct Tasks {
    /// The executor running the background tasks (from `EngineConfig::maintenance`; `None`
    /// under `Maintenance::Manual`).
    executor: Option<std::sync::Arc<dyn Executor>>,
    /// Whether the engine built the executor (`Maintenance::Background`): it shuts it down
    /// after stopping its tasks.
    owned_executor: bool,
    /// This state itself, for the tasks it spawns (`Arc::new_cyclic`).
    weak: std::sync::Weak<EngineInner>,
    /// One maintenance task per representation (Phase 10 spec, F4); emptied by
    /// `Engine::drop`, after which no task is spawned.
    tasks: std::sync::Mutex<Option<std::collections::BTreeMap<RepId, TaskHandle>>>,
    /// Whether a background executor runs maintenance.
    background: AtomicBool,
    /// The storage tasks (one per LSM table) and the checkpoint task (spawned with the first
    /// LSM table); emptied by `Engine::drop`.
    /// Shared with build tasks, which remove their own handle once finished (Phase 30b).
    storage_tasks: StorageTasks,
    /// Registered with the clock (`Clock::on_advance`): a `SimClock` move wakes stalled
    /// committers so they re-read the clock.
    _clock_wake: std::sync::Arc<dyn Fn() + Send + Sync>,
    /// Phase 30b (wake points): a commit woke the checkpoint task for the WAL-volume rule and
    /// its step has not started since (so only the commit that crosses the volume wakes it).
    checkpoint_woken: AtomicBool,
    /// Phase 30b: rollovers that used a WAL spare when a commit last looked (a change wakes the
    /// spare task).
    spares_seen: AtomicU64,
    /// Phase 30b (ADR-0042 decision 3): the GC task's due rule (a leaf lock, never held
    /// across a pass).
    gc_task: rizzdb_base::sync::Mutex<retention::GcTaskState>,
    /// Phase 30b (ADR-0042 decision 4): the tasks' unresolved failures.
    errors: events::BackgroundErrors,
    /// Phase 30b: registered with the clock (`Clock::on_advance`): a move notifies every
    /// index's waits (`wait_until_covered`). Set by `Engine::start`.
    coverage_clock_wake: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// Phase 30b (`Engine::settle`): what the tasks' last steps found.
    settle: settle::SettleState,
}

/// [`EngineInner`]'s ordered-index builds (Phase 23, `crate::build`; Phase 29c, criterion 7).
struct IndexBuilds {
    /// Phase 23: the ordered-index builds in progress (`crate::build`; a leaf map lock).
    builds: std::sync::Mutex<
        std::collections::BTreeMap<
            rizzdb_core::IndexId,
            std::sync::Arc<std::sync::Mutex<build::BuildJob>>,
        >,
    >,
    /// Phase 23: builds that failed, with the reason `wait_index_ready` returns.
    build_failures:
        std::sync::Mutex<std::collections::BTreeMap<rizzdb_core::IndexId, rizzdb_core::Error>>,
}

/// [`EngineInner`]'s test hooks and probes (Phase 29c, criterion 7), in the order the fields
/// had in it.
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
    /// Phase 23, **test only:** run before every backfill scan chunk.
    build_hook: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// Phase 23, **test only:** run in an ordered create's drained section just before its
    /// `CreateIndex` append (review of items 10–11, M-1).
    create_index_hook: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// Phase 30b, **test only:** run in an index drop after its section, before the index
    /// leaves the maps (review of 30b, D3).
    drop_index_hook: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// Phase 26, **test only:** run at each point of a backup (`crate::backup`).
    backup_hook: std::sync::Mutex<Option<BackupHook>>,
    /// **Test only:** called with `true` right after a checkpoint capture entered the commit
    /// section and with `false` right before it leaves it (`EngineInner::set_capture_probe`).
    capture_probe: CaptureProbeCell,
}

/// The storage-side tasks' handles (`None` once stopped).
type StorageTasks =
    std::sync::Arc<std::sync::Mutex<Option<std::collections::BTreeMap<StorageTask, TaskHandle>>>>;

/// A storage-side task (Phase 13b).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum StorageTask {
    /// The storage task of an LSM table.
    Table(TableId),
    /// The engine's checkpoint task.
    Checkpoint,
    /// Prepares preallocated WAL segments (Phase 20 item 4).
    WalSpare,
    /// Phase 23: the online build of an ordered index (`crate::build`).
    Build(rizzdb_core::IndexId),
    /// Phase 30b: version garbage collection (ADR-0042 decision 3).
    Gc,
}

/// Spawns a task into `map` under `key` (Phase 30b): nothing once the map is stopped (`None`,
/// `Engine::drop`) or, with `once`, while it holds `key`. The executor's lock is taken with the
/// map's lock released (the pool's lock is a leaf, spec "Concurrency"); a task spawned while
/// the map was stopped, or for a `once` key another thread inserted meanwhile, is stopped again.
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

impl EngineInner {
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
        let _bulk = if take_bulk_read {
            Some(
                self.commit
                    .bulk_gate
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        } else {
            None
        };
        let flag = rizzdb_base::locks::enter_commit_section();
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
        })
    }

    /// The commit section **without draining** (Phase 20 spec, `sequence_section`): for the
    /// commit's sequence and publish steps and the test getters (`wal_sync_stats`,
    /// `conflict_table_len`, `subscription_count`). It skips the maintenance priority gate.
    /// Commits may be in flight (`visible_ts ≤ assigned_ts`). `None` if the mutex is poisoned.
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
        let mut section = self.lock_section()?;
        self.drain(&mut section).then_some(section)
    }

    /// Like [`EngineInner::commit_section`] when the caller already holds `bulk_gate`'s write
    /// lock.
    pub(crate) fn commit_section_under_bulk_gate(&self) -> Option<CommitGuard<'_>> {
        let mut section = self.lock_section_mode(false)?;
        self.drain(&mut section).then_some(section)
    }

    /// The drain of [`EngineInner::commit_section`]; `false` if it could not finish (poisoned,
    /// or its sync failed, which poisons).
    fn drain(&self, section: &mut CommitGuard<'_>) -> bool {
        let assigned = self.commit.assigned_ts.load(Ordering::Acquire);
        let quiescent = |e: &Self| {
            e.commit.visible_ts.load(Ordering::Acquire) == assigned
                && e.commit.durable_ts.load(Ordering::Acquire) >= assigned
        };
        if !quiescent(self) {
            if self.poisoned.load(Ordering::Acquire) {
                return false;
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
                        return false;
                    }
                }
            }
            self.publish_ready(section);
            if !quiescent(self) {
                return false;
            }
        }
        debug_assert!(section.queue.is_empty(), "drained");
        // (A DDL whose sync failed appended without advancing `assigned_ts`; it poisoned.)
        debug_assert!(
            self.poisoned.load(Ordering::Acquire)
                || section.durable.meta().visible_ts.get() == assigned,
            "the durable meta is appended through assigned_ts"
        );
        true
    }

    /// Poisons the engine and wakes every waiter of the durability leader (ADR-0023 decision
    /// 6).
    pub(crate) fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
        self.commit.leader.wake_all(&self.locks);
    }

    /// Publishes the queue's head while it is publishable (flat combining, ADR-0023 decision
    /// 2.4), in `commit_ts` order, then refreshes `lowest_pending_sync`. In the commit section.
    pub(crate) fn publish_ready(&self, section: &mut CommitGuard<'_>) {
        let mut published = false;
        while let Some(pending) =
            pipeline::next_publishable(&mut section.queue, &self.commit.durable_ts)
        {
            self.publish_one(section, pending);
            published = true;
        }
        pipeline::refresh_pending_sync(&section.queue, &self.commit.lowest_pending_sync);
        if published {
            section.mark(anatomy::CommitPhase::Publish);
        }
    }

    /// Publishes one sequenced commit (Phase 11 order, unchanged by Phase 20): apply to the
    /// authorities (an unwind poisons), apply to the attached synchronous representations (an
    /// unwind disconnects only that one) and advance their coverage, push to the commit stream,
    /// publish `visible_ts`.
    fn publish_one(&self, section: &mut CommitGuard<'_>, pending: pipeline::Pending) {
        let pipeline::Pending {
            record,
            prevs,
            images,
            deltas,
            tables,
            ..
        } = pending;
        let commit_ts = record.commit_ts();
        debug_assert_eq!(
            commit_ts.get(),
            self.commit.visible_ts.load(Ordering::Acquire) + 1,
            "published in commit_ts order"
        );
        // Only an authority (or publication) failure poisons; representation applies catch
        // their own unwinds (ADR-0016).
        let _poison = PoisonOnUnwind(&self.poisoned);
        // Touched-only (ADR-0024 decision 3): the tables `prepare` resolved, no catalog lookup.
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
                section
                    .sync
                    .apply(&record, &images, &self.locks, &self.reps.sync_stats);
                if let Record::Commit(c) = &record {
                    self.fts.apply_commit(c, &images);
                    self.json_bitmaps.apply_commit(c, &images);
                }
                section.mark(anatomy::CommitPhase::SyncApply);
                section.publish(&record, &images);
                section.mark(anatomy::CommitPhase::Subscription);
            },
        );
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
    #[allow(clippy::disallowed_methods)] // Phase 10 spec, "Clock seam": measurement only
    pub(crate) fn await_visible(
        &self,
        commit_ts: Timestamp,
        times: Option<&std::cell::Cell<(std::time::Duration, std::time::Duration)>>,
    ) -> bool {
        let marks = pipeline::Watermarks {
            visible: &self.commit.visible_ts,
            durable: &self.commit.durable_ts,
            lowest_pending_sync: &self.commit.lowest_pending_sync,
            poisoned: &self.poisoned,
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
                    self.poisoned.store(true, Ordering::Release);
                }
                synced
            },
            || {
                let started = times.map(|_| std::time::Instant::now());
                let Some(mut section) = self.sequence_section() else {
                    return false;
                };
                section.set_kind(anatomy::SectionKind::Commit);
                self.publish_ready(&mut section);
                drop(section);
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
            &self.poisoned,
            target,
            |point: &rizzdb_log::wal::SyncPoint| point.sync().ok().map(Timestamp::get),
        );
        if durable().get() >= target {
            Ok(durable())
        } else {
            Err(rizzdb_core::Error::CommitOutcomeUnknown)
        }
    }

    /// A clean close (code review of Phase 20, finding 1a): the drain makes every assigned
    /// commit durable, then the WAL starts a new empty segment, so the last group of frames
    /// lies in a segment that is not the last one and admits no tear. A poisoned engine is not
    /// sealed (`Poisoned`); after an error the next open recovers as after a crash.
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

    /// The close (`Engine::close` and `Engine::drop`; spec "Close"): the gate's barrier, the
    /// compaction jobs in memory finished, the tasks stopped and an owned pool shut down (no
    /// engine lock held while its workers are joined), the WAL sealed. Returns the first error
    /// of the jobs, then of the seal, then of the background map.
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
        // (4)
        let close_ts = self.visible_ts();
        if let Err(e) = self.fts.persist_dirty(self.vfs.as_ref(), close_ts) {
            first.get_or_insert(e);
        }
        if let Err(e) = self.json_bitmaps.persist_dirty(self.vfs.as_ref(), close_ts) {
            first.get_or_insert(e);
        }
        if let Err(e) = self.seal_on_close() {
            first.get_or_insert(e);
        }
        if first.is_none() {
            first = rizzdb_base::sync::lock(&self.tasks.errors).first_error();
        }
        first.map_or(Ok(()), Err)
    }

    /// Step 1 of the close (`Engine::close`, `Engine::drop`): sets `closed` and passes the storage gate's
    /// barrier, then wakes the waits only a task would end (stalled committers,
    /// `wait_index_ready`, forced queries waiting for a re-attach), which hold no gate, so they
    /// return `Closed`.
    fn close(&self) {
        self.close.close();
        self.lsm_env.progress.bump();
        for shared in self.index_states() {
            shared.rep.control().notify();
        }
    }

    /// Prepares the next preallocated WAL segment if none is ready (outside every lock;
    /// Phase 20 item 4). Returns whether it made one; an error is recorded (Phase 30b) and left
    /// to the rollover, which then creates its segment itself. A storage entry point (nothing after the close).
    pub(crate) fn wal_spare_step(&self) -> bool {
        let Ok(_gate) = self.close.enter() else {
            return false;
        };
        let Some(maker) = &self.commit.wal_spare else {
            return false;
        };
        // Phase 30b (I3): a failure is recorded; a call after which no failure counts clears
        // it (one skipped by the backoff does not).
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

    /// Phase 30b (wake points): wakes storage-side task `key` for new work (nothing without
    /// it), which `Engine::settle` then waits for ([`EngineInner::note_news`]).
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

    /// Phase 30b: a failing step's retry: wakes task `key` at `at` (the engine's clock), if it
    /// is in the future. Only on the engine's own pool, which reads the engine's clock; another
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

    /// Phase 30b: wakes representation `rep`'s maintenance task (now, or at `at`).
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

    /// Phase 30b: wakes the storage task of every LSM table that has new storage work since its
    /// last step (a freeze, an install: [`table::LsmStorage::take_news`]); one atomic load per
    /// table without. Called with no lock held, after a checkpoint, a DDL statement or a build
    /// step (which freeze and install outside the table's own task).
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

    /// Phase 30b (spec "Wake points", commit): after a commit published, with no lock held:
    /// wakes the storage task of each written table whose memtable was frozen (by this or an
    /// earlier publish), the checkpoint task once the WAL appended since the last capture
    /// crossed `checkpoint_wal_bytes`, and the spare task once a rollover took the spare.
    /// Atomic loads when nothing is due.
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

    /// The commit section for a transaction's sequence step: the maintenance priority gate
    /// (kept, Phase 20 implementation notes), then the non-draining acquisition. `None` if the
    /// mutex is poisoned.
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
    #[allow(clippy::disallowed_methods)] // measurement only (Phase 10 spec, "Clock seam")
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

    /// The freeze and capture point of a **drained** section (Phase 21 P6, P7): `visible_ts`,
    /// which equals `assigned_ts` there (debug-asserted), so no sequenced commit is above it
    /// unpublished. The section guard is the witness that the caller holds the section.
    pub(crate) fn drained_visible_ts(&self, section: &CommitGuard<'_>) -> Timestamp {
        let visible = self.visible_ts();
        debug_assert!(
            section.queue.is_empty() && visible == self.assigned_ts(),
            "engine bug: a freeze point taken in a section that is not drained"
        );
        visible
    }

    /// Debug builds: a read of table storage outside a `Txn` happens at a snapshot at or below
    /// `visible_ts` (Phase 21: the coverage upper bound; the per-table checks are gone).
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
        self.poisoned.load(Ordering::Acquire) || self.commit.section.is_poisoned()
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

#[cfg(all(test, not(loom)))]
#[path = "checkpoint_capture_tests.rs"]
mod derived_tests;

#[cfg(all(test, not(loom)))]
mod sync_tests;

#[cfg(all(test, not(loom)))]
mod index_file_engine_tests;
