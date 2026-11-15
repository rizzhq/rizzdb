//! Transactions for NexDB (ADR 0003, 0005, 0006, 0013): the per-table authorities behind the
//! [`Authority`] trait, the serialized commit section on top of the durable layer, snapshot
//! pins and version GC.
//!
//! Locks (Phase 2 spec, "Locks"; Phase 8 spec, "Catalog and tables"; Phase 13a spec, "Lock
//! order"): checkpoint-run mutex → GC mutex → maintenance mutexes → commit mutex → store lock →
//! manifest mutex → authority lock → root cells → leaves (registry, subscription queues), as
//! ranks checked in debug builds ([`locks::rank`]); the manifest mutex is never taken with a
//! commit, store or authority lock held. An authority lock is never held together with a
//! projection or index lock; the pin keeps `read_ts` readable.

mod accessors;
pub mod anatomy;
pub mod authority;
mod checked_vfs;
mod checkpoint_capture;
pub mod clock;
mod columnar;
mod config;
mod conflict;
mod ddl;
mod executor;
mod handover;
mod index;
mod index_file;
mod loaded;
pub mod locks;
#[cfg(all(test, loom))]
mod loom_read_guard;
mod lsm;
mod lsm_control;
mod maintenance;
mod open;
mod pbitmap;
mod persist;
mod pmap;
mod projection;
mod recovery;
mod reference;
pub mod registry;
pub mod repr;
mod retention;
mod root;
mod stats;
mod storage;
mod store;
mod stream;
mod sync;
mod synchronous;
pub mod testing;
mod txn;

pub(crate) use accessors::EngineSource;
pub use accessors::RepresentationBytes;
pub use authority::{Authority, ColumnChunk, ColumnScan};
pub use checkpoint_capture::{CaptureProbe, CheckpointHook};
pub(crate) use checkpoint_capture::{
    CaptureProbeCell, CapturedTable, CheckpointCapture, write_and_install,
};
pub use clock::{Clock, MonoTime, SimClock, SystemClock};
pub use config::{EngineConfig, PinPolicy, RetentionBudget, TestHooks};
pub use executor::{Executor, Step, TaskHandle, ThreadExecutor};
pub use index::IndexStats;
pub use locks::{LockClass, LockStatsSnapshot};
pub use lsm::{LSM_TINY_VAR, LsmConfig, LsmStatus, RowStorage, STORAGE_VAR, lsm_tiny};
pub use projection::ProjectionStats;
pub use registry::{
    Horizons, MaintenancePurpose, PinAge, PinAges, PinKind, Revocation, SnapshotPin,
    SnapshotRegistry,
};
pub use repr::{RepId, Representation};
pub(crate) use retention::RetentionCounters;
pub use retention::RetentionStats;
pub use root::Lifecycle;
/// The lifecycle of a synchronous representation: the same type as [`Lifecycle`] (kept for
/// callers of Phase 11 item 7).
pub use root::Lifecycle as SyncLifecycle;
pub use storage::LsmStats;
pub use store::{GcStats, PruneStep};
pub use stream::Subscription;
pub use synchronous::{SyncStats, WaitHistogram};
pub use txn::{ReadTxn, Txn, TxnKind};

use nexdb_core::{Result, TableId, Timestamp};
use nexdb_log::{CatalogHistory, Checkpointer, Durable, Record, RecoveryReport, Vfs};
pub use nexdb_log::{InvalidRecordPolicy, Truncation};

use crate::lsm::LsmAuthority;

use crate::store::Store;
use crate::sync::{Arc, AtomicBool, AtomicU64, Ordering, RwLock};

pub(crate) struct CommitSection {
    /// The WAL writer and the row-free meta state (Phase 10 item 6b: no row mirror).
    pub durable: Durable,
    /// The recent-change table commit validation reads (ADR 0017); empty after recovery.
    pub conflicts: conflict::ConflictTable,
    /// Commit-stream subscriptions; pushed to inside the commit section (Phase 4, ADR 0003).
    pub subscriptions: Vec<std::sync::Arc<Subscription>>,
    /// Writers of attached synchronous representations (Phase 11 spec, "Single-writer rule").
    pub sync: synchronous::SyncReps,
    /// The catalog history (Phase 13a, review 13a-10): extended by every DDL commit after its
    /// WAL write (`Arc::make_mut`); a checkpoint's capture clones the `Arc`. A DDL commit while
    /// a checkpoint still holds the captured `Arc` deep-copies the history inside the commit
    /// section: O(DDL records), bounded by the catalog's size, not by rows (accepted for P1,
    /// code review of item 5a; an append-only shared form is a later optimization if DDL
    /// volume grows). Otherwise the push is in place.
    pub history: std::sync::Arc<CatalogHistory>,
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
    pub fn publish(&mut self, record: &Record) {
        publish_to(&mut self.subscriptions, record);
    }
}

/// Pushes `record` to every subscription, dropping the disconnected and cancelled ones (the
/// commit section's publication; also driven by the handover loom model).
pub(crate) fn publish_to(subscriptions: &mut Vec<std::sync::Arc<Subscription>>, record: &Record) {
    if subscriptions.is_empty() {
        return;
    }
    let record = std::sync::Arc::new(record.clone());
    subscriptions.retain(|s| s.push(record.clone()));
}

/// The commit-section guard: the timed commit mutex guard plus the thread's in-section flag
/// (released in that order); then the roots and writers retired during the section are
/// dropped, outside the commit mutex (Phase 11 spec, `SyncReps::retired`).
pub(crate) struct CommitGuard<'a> {
    /// Always `Some` until dropped.
    timed: Option<locks::Timed<'a, std::sync::MutexGuard<'a, CommitSection>>>,
    flag: Option<locks::SectionGuard>,
    /// `SyncStats::maintenance_holds` when a maintenance install holds the section: made even
    /// again before the mutex is released.
    maintenance: Option<&'a std::sync::atomic::AtomicU64>,
    /// The hold's anatomy while lock statistics are on (Phase 13b item 2a), ended just before
    /// the release and recorded into the engine's counters just after it.
    anatomy: Option<(anatomy::Recorder, &'a anatomy::AnatomyStats)>,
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
/// state and stop when the last handle is dropped.
pub struct Engine {
    inner: std::sync::Arc<EngineInner>,
}

impl Drop for Engine {
    /// Stops and drains every maintenance task before the inner state is released; the
    /// executor stays usable for other engines.
    fn drop(&mut self) {
        self.inner.stop_tasks();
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
    fn start(mut inner: EngineInner) -> Self {
        let inner = std::sync::Arc::new_cyclic(|weak| {
            inner.weak = weak.clone();
            inner
        });
        for rep in inner.rep_ids() {
            inner.spawn_task(rep);
        }
        // After recovery's re-persist (review 13b-3.2): one storage task per LSM table.
        for lsm in inner.lsm_list() {
            inner.spawn_storage_task(lsm.table());
        }
        Self { inner }
    }

    /// Creates a database in an empty directory.
    pub fn create(vfs: std::sync::Arc<dyn Vfs>, mut config: EngineConfig) -> Result<Self> {
        let counters = std::sync::Arc::<storage::StorageCounters>::default();
        let vfs = checked_vfs::CheckedVfs::wrap(vfs, counters.section_io.clone());
        if config.row_storage.is_lsm() {
            config.durable.segment_size = config.durable.segment_size.min(config.lsm.segment_cap());
        }
        let (durable, checkpointer) = Durable::create(vfs.clone(), config.durable.clone())?;
        let locks = std::sync::Arc::new(locks::LockStats::new(config.lock_stats));
        let env =
            lsm::LsmEnv::with_engine(vfs.clone(), checkpointer.retire_queue(), &config, counters);
        Ok(Self::start(EngineInner::from_parts(
            durable,
            checkpointer,
            std::sync::Arc::default(),
            std::collections::BTreeMap::new(),
            locks,
            config,
            vfs,
            env,
            loaded::Recovered::default(),
        )))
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
    /// The errors of `nexdb_log::recovery::{plan, replay, finish}`, `CheckpointCorrupted` for a
    /// component file that is not what its manifest recorded, `Unsupported` for an LSM
    /// component (Phase 13b), and the re-persist checkpoint's errors.
    pub fn open(vfs: std::sync::Arc<dyn Vfs>, config: EngineConfig) -> Result<Self> {
        Ok(Self::start(recovery::open(vfs, config)?))
    }
}

/// The engine's shared state; reached through [`Engine`].
pub struct EngineInner {
    config: EngineConfig,
    /// The executor running one maintenance task per representation (taken from the config).
    executor: Option<std::sync::Arc<dyn Executor>>,
    /// This state itself, for the tasks it spawns (`Arc::new_cyclic`).
    weak: std::sync::Weak<EngineInner>,
    /// One maintenance task per representation (Phase 10 spec, F4); emptied by
    /// `Engine::drop`, after which no task is spawned.
    tasks: std::sync::Mutex<Option<std::collections::BTreeMap<RepId, TaskHandle>>>,
    /// Per representation, the maintenance mutex (`try_lock`): a task and a caller of
    /// `maintain()` never maintain the same representation at once; the only structural
    /// writer of a projection or setter of index bits holds it.
    maintenance:
        std::sync::Mutex<std::collections::BTreeMap<RepId, std::sync::Arc<std::sync::Mutex<()>>>>,
    /// Column projection states (map lock is a leaf).
    pub(crate) projections: projection::Projections,
    /// Run-wide projection counters.
    pub(crate) projection_stats: ProjectionStats,
    /// Bitmap indexes (map lock is a leaf).
    pub(crate) indexes: index::Indexes,
    /// Run-wide index counters (shared with the index writers).
    pub(crate) index_stats: std::sync::Arc<IndexStats>,
    /// Run-wide counters of the synchronous framework (Phase 11).
    pub(crate) sync_stats: std::sync::Arc<SyncStats>,
    /// Commit-section anatomy (Phase 13b item 2a; recorded with lock statistics on).
    anatomy: anatomy::AnatomyStats,
    /// Maintenance installs waiting for the commit mutex (maintenance priority, ADR 0016
    /// amendment 10); committers wait on `priority_gate` while it is nonzero.
    pub(crate) maintenance_waiting: std::sync::atomic::AtomicUsize,
    /// Notified when a waiting maintenance install got the commit mutex.
    priority_gate: (std::sync::Mutex<()>, std::sync::Condvar),
    /// Whether a background executor runs maintenance.
    background: AtomicBool,
    /// The commit section; a plain std mutex (not modelled by loom).
    pub(crate) commit: std::sync::Mutex<CommitSection>,
    /// The checkpoint-run mutex (rank 1, Phase 13a spec, "Engine checkpoint"): serializes
    /// `checkpoint()` calls for their whole duration; taken by nothing else. Checkpoints read
    /// rows from a maintenance pin outside the commit section (Phase 10 spec).
    checkpoint_run: std::sync::Mutex<()>,
    /// The manifest mutex (rank 6; ADR 0012's single writer of manifests): held for id
    /// allocation, an install and cleanup, never while a commit, store or authority lock is
    /// held; the commit section never takes it.
    manifest: std::sync::Mutex<Checkpointer>,
    /// The database directory (component files are written in place).
    vfs: std::sync::Arc<dyn Vfs>,
    /// **Test only:** runs before every checkpoint chunk read (deterministic interleaving).
    checkpoint_hook: std::sync::Mutex<Option<CheckpointHook>>,
    pub(crate) poisoned: AtomicBool,
    pub(crate) visible_ts: AtomicU64,
    /// The highest conflict horizon GC published; commits prune the recent-change table up to
    /// it (ADR 0017). GC never takes the commit mutex.
    pub(crate) conflict_horizon: AtomicU64,
    /// The version horizon GC last pruned the authorities at (`fetch_max` after the prune,
    /// Release); representation tasks load it fresh for their own prunes (Phase 11 spec, GC).
    pub(crate) version_horizon: AtomicU64,
    /// The catalog and every table's authority (Phase 8: a catalog lock, not held across row
    /// work).
    pub(crate) store: RwLock<Store>,
    /// Lock wait and hold statistics (ADR 0019), shared with authorities, the registry and
    /// subscriptions.
    pub(crate) locks: std::sync::Arc<locks::LockStats>,
    pub(crate) registry: Arc<SnapshotRegistry>,
    /// Serializes `gc()` (lock order: GC mutex, then one registry, authority, projection or
    /// index lock at a time).
    gc: std::sync::Mutex<()>,
    retention: RetentionCounters,
    next_txn_id: AtomicU64,
    /// What the recovery that opened the engine found and did (default after `create`).
    recovery: RecoveryReport,
    /// What the LSM authorities share (directory, retire queue, block cache).
    pub(crate) lsm_env: std::sync::Arc<lsm::LsmEnv>,
    /// The LSM tables' authorities, typed (storage tasks, stalls, test hooks). A leaf lock.
    pub(crate) lsm_tables:
        std::sync::RwLock<std::collections::BTreeMap<TableId, std::sync::Arc<LsmAuthority>>>,
    /// The storage tasks (one per LSM table) and the checkpoint task (spawned with the first
    /// LSM table); emptied by `Engine::drop`.
    storage_tasks: std::sync::Mutex<Option<std::collections::BTreeMap<StorageTask, TaskHandle>>>,
    /// The WAL's appended-bytes counter (`Durable::appended_counter`).
    pub(crate) wal_appended: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// `wal_appended` at the last checkpoint capture (the checkpoint task's WAL-volume rule).
    pub(crate) checkpoint_wal_mark: std::sync::atomic::AtomicU64,
    /// Steps of the last checkpoint capture (tables + representations; work-bound test).
    capture_steps: std::sync::atomic::AtomicU64,
    /// **Test only:** called with `true` right after a checkpoint capture entered the commit
    /// section and with `false` right before it leaves it ([`EngineInner::set_capture_probe`]).
    capture_probe: CaptureProbeCell,
    /// Registered with the clock (`Clock::on_advance`): a `SimClock` move wakes stalled
    /// committers so they re-read the clock.
    _clock_wake: std::sync::Arc<dyn Fn() + Send + Sync>,
}

/// A storage-side task (Phase 13b).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum StorageTask {
    /// The storage task of an LSM table.
    Table(TableId),
    /// The engine's checkpoint task.
    Checkpoint,
}

/// A table's authority as the engine holds it: the trait object (possibly wrapped by the
/// read-fault test authority) and, for an LSM table, the typed handle.
pub(crate) struct TableAuthority {
    pub authority: std::sync::Arc<dyn Authority>,
    pub lsm: Option<std::sync::Arc<LsmAuthority>>,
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

    /// Read-locks the store, timed (ADR 0019).
    pub(crate) fn store_read(&self) -> locks::Timed<'_, crate::sync::RwLockReadGuard<'_, Store>> {
        self.locks.read(&self.store, LockClass::Store)
    }

    /// Locks the commit section, timed; `None` if the mutex is poisoned. While the guard
    /// lives, this thread is inside the commit section: its holds report no work and
    /// authority reads are engine bugs (ADR 0019 amendment 2).
    pub(crate) fn commit_section(&self) -> Option<CommitGuard<'_>> {
        let flag = locks::enter_commit_section();
        let timed = self.locks.lock_std(&self.commit, LockClass::Commit)?;
        let anatomy = self
            .locks
            .enabled()
            .then(|| (anatomy::Recorder::start(), &self.anatomy));
        Some(CommitGuard {
            timed: Some(timed),
            flag: Some(flag),
            maintenance: None,
            anatomy,
        })
    }

    /// The commit section for a maintenance install (through
    /// [`EngineInner::maintenance_section`]): marks it in `SyncStats::maintenance_holds` while
    /// held, so committers' waits behind it are attributed to maintenance (latency run).
    /// `None` if the mutex is poisoned.
    fn install_section(&self) -> Option<CommitGuard<'_>> {
        let mut section = self.commit_section()?;
        section.set_kind(anatomy::SectionKind::Maintenance);
        let holds = &self.sync_stats.maintenance_holds;
        holds.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        section.maintenance = Some(holds);
        Some(section)
    }

    /// The commit section for a committer (a transaction's commit, DDL): while a maintenance
    /// install waits for the commit mutex, first waits for it up to
    /// `maintenance_priority_wait` (clock seam), then proceeds regardless (ADR 0016 amendment
    /// 10). `None` if the mutex is poisoned.
    pub(crate) fn committer_section(&self) -> Option<CommitGuard<'_>> {
        if self
            .maintenance_waiting
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
        {
            self.sync_stats
                .priority_waits
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let deadline = self
                .clock()
                .now()
                .saturating_add(self.config.maintenance_priority_wait);
            let (mutex, condvar) = &self.priority_gate;
            let mut guard = mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while self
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
        if !self.locks.enabled() {
            return self.commit_section();
        }
        self.timed_committer_section()
    }

    /// [`EngineInner::commit_section`] for a committer, recording its wait for the commit
    /// mutex, and separately the waits that overlapped a maintenance install's section
    /// (`maintenance_holds` odd before the wait, or changed during it; measurement only).
    #[allow(clippy::disallowed_methods)] // measurement only (Phase 10 spec, "Clock seam")
    fn timed_committer_section(&self) -> Option<CommitGuard<'_>> {
        let holds = &self.sync_stats.maintenance_holds;
        let before = holds.load(std::sync::atomic::Ordering::Acquire);
        let started = std::time::Instant::now();
        let section = self.commit_section();
        let wait = started.elapsed();
        let after = holds.load(std::sync::atomic::Ordering::Acquire);
        self.sync_stats.commit_waits.record(wait);
        if before % 2 == 1 || after != before {
            self.sync_stats.maintenance_waits.record(wait);
        }
        section
    }

    /// The commit section for a maintenance install (handover attach, follower registration
    /// and swap install, run-merge install, index prune install): signals committers to let it pass, takes the mutex, then wakes
    /// them. `None` if the mutex is poisoned.
    pub(crate) fn maintenance_section(&self) -> Option<CommitGuard<'_>> {
        self.maintenance_waiting
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let section = self.install_section();
        self.maintenance_waiting
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        self.notify_priority_gate();
        section
    }

    /// Wakes committers waiting for a maintenance install (also the `SimClock` test hook).
    pub(crate) fn notify_priority_gate(&self) {
        let _guard = self
            .priority_gate
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.priority_gate.1.notify_all();
    }

    /// The batch size of bounded operations (`TestHooks::work_batch`).
    pub(crate) fn work_batch(&self) -> usize {
        self.config.test.work_batch.max(1)
    }

    /// The last published commit timestamp.
    pub fn visible_ts(&self) -> Timestamp {
        Timestamp::new(self.visible_ts.load(Ordering::Acquire))
    }

    /// Whether a commit failure poisoned the engine.
    pub fn poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire) || self.commit.is_poisoned()
    }

    /// The engine's clock (ADR 0017 clock seam).
    pub(crate) fn clock(&self) -> &dyn Clock {
        &*self.config.clock
    }

    /// A table's authority, if the table exists (store lock released on return).
    pub(crate) fn authority(&self, table: TableId) -> Option<std::sync::Arc<dyn Authority>> {
        self.store_read().tables.get(&table).cloned()
    }

    /// Every table's authority (store lock released on return).
    pub(crate) fn authorities(&self) -> Vec<std::sync::Arc<dyn Authority>> {
        self.store_read().tables.values().cloned().collect()
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used, clippy::disallowed_methods)] // ADR 0011: a real thread holds the lock
#[path = "lib_tests.rs"]
mod tests;

#[cfg(all(test, not(loom)))]
#[path = "checkpoint_capture_tests.rs"]
mod derived_tests;
