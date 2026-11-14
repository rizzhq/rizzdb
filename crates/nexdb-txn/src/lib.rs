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

pub mod anatomy;
pub mod authority;
mod checked_vfs;
pub mod clock;
mod columnar;
mod conflict;
mod executor;
mod handover;
mod index;
mod index_file;
mod loaded;
pub mod locks;
#[cfg(all(test, loom))]
mod loom_read_guard;
mod lsm;
mod pbitmap;
mod persist;
mod pmap;
mod projection;
mod recovery;
mod reference;
pub mod registry;
pub mod repr;
mod root;
mod storage;
mod store;
mod stream;
mod sync;
mod synchronous;
pub mod testing;
mod txn;

pub use authority::{Authority, ColumnChunk, ColumnScan};
pub use clock::{Clock, MonoTime, SimClock, SystemClock};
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
pub use root::Lifecycle;
/// The lifecycle of a synchronous representation: the same type as [`Lifecycle`] (kept for
/// callers of Phase 11 item 7).
pub use root::Lifecycle as SyncLifecycle;
pub use storage::LsmStats;
pub use store::{GcStats, PruneStep};
pub use stream::Subscription;
pub use synchronous::{SyncStats, WaitHistogram};
pub use txn::{ReadTxn, Txn, TxnKind};

use nexdb_core::{
    ColumnDef, ColumnId, Error, IndexDef, IndexId, ProjectionDef, ProjectionId, Result, TableDef,
    TableDefInput, TableId, Timestamp, TxnId, Value,
};
use nexdb_log::checkpoint::{CheckpointStats, manifest_name};
use nexdb_log::components::{TableFileReader, write_system_file};
use nexdb_log::files::corrupted;
use nexdb_log::manifest::{
    DerivedState, FullStateEntry, ManifestV2, RepKey, SystemEntry, TableComponent,
};
use nexdb_log::{
    CatalogChange, CatalogHistory, CatalogRecord, CheckpointSource, Checkpointer, Durable,
    DurableConfig, DurableMeta, Record, RecoveryReport, Vfs,
};
pub use nexdb_log::{InvalidRecordPolicy, Truncation};

use crate::authority::{CheckpointTicket, ComponentEdit, ComponentFiles, lock_manifest};
use crate::lsm::LsmAuthority;
use crate::persist::{CapturedRep, RepCapture};
use crate::reference::RefAuthority;

/// Phase 15: a manifest component that does not match the catalog's storage of its table.
fn component_mismatch(def: &TableDef, kind: &str) -> Error {
    Error::CheckpointCorrupted {
        file: "manifest".to_owned(),
        reason: format!(
            "table {} of storage {:?} has {kind} component",
            def.name, def.storage
        ),
    }
}

/// `Unsupported` for an LSM table (row- or column-primary) opened or created under
/// `RowStorage::Reference`.
fn lsm_unsupported(name: &str) -> Error {
    Error::Unsupported {
        message: format!("table {name} is stored as an LSM tree"),
    }
}
use crate::store::{CatalogEntry, IndexEntry, ProjectionEntry, Store, apply_ddl_and_publish};
use crate::sync::{Arc, AtomicBool, AtomicU64, Ordering, RwLock, write};

/// How long snapshots may live (ADR 0017, "Pin policy").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinPolicy {
    /// Hard age limit of a read-write transaction (default 15 minutes): past it, its next
    /// operation and its commit fail with `SnapshotTooOld`, and GC excludes its pin from both
    /// horizons.
    pub read_write_limit: std::time::Duration,
    /// A read-only snapshot at most this old (default 24 hours) is never revoked.
    pub read_only_guarantee: std::time::Duration,
    /// Retained bytes above which GC revokes read-only snapshots older than the guarantee.
    pub retention_budget: RetentionBudget,
}

impl Default for PinPolicy {
    fn default() -> Self {
        Self {
            read_write_limit: std::time::Duration::from_secs(15 * 60),
            read_only_guarantee: std::time::Duration::from_secs(24 * 60 * 60),
            retention_budget: RetentionBudget::Auto { min_bytes: 1 << 30 },
        }
    }
}

/// The retention budget (ADR 0017).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetentionBudget {
    /// `max(live bytes of all authorities, min_bytes)`; default `min_bytes` = 1 GiB.
    Auto {
        /// The budget's floor.
        min_bytes: u64,
    },
    /// A fixed number of bytes.
    Fixed(u64),
}

impl RetentionBudget {
    /// The budget for `live` bytes of live data.
    pub fn bytes(self, live: u64) -> u64 {
        match self {
            RetentionBudget::Auto { min_bytes } => live.max(min_bytes),
            RetentionBudget::Fixed(n) => n,
        }
    }
}

/// Retention metrics (ADR 0017; the engine has no logger, so over-budget is a flag and a
/// counter).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetentionStats {
    /// Both horizons now.
    pub horizons: Horizons,
    /// Oldest pin ages per kind and maintenance purpose.
    pub ages: PinAges,
    /// Retained bytes between the horizons now (all authorities).
    pub retained_bytes: u64,
    /// Live data size now (all authorities).
    pub live_bytes: u64,
    /// The budget for that live size.
    pub budget: u64,
    /// The last GC ended over budget with nothing revocable (the guarantee won).
    pub over_budget: bool,
    /// Read-only snapshots revoked.
    pub revocations: u64,
    /// GC passes that ended over budget.
    pub over_budget_passes: u64,
    /// Read-write transactions excluded for their age.
    pub expirations: u64,
    /// Pending compactions cancelled with their pins.
    pub cancelled_compactions: u64,
}

/// Counters behind [`RetentionStats`].
#[derive(Debug, Default)]
struct RetentionCounters {
    over_budget: std::sync::atomic::AtomicBool,
    over_budget_passes: std::sync::atomic::AtomicU64,
    cancelled_compactions: std::sync::atomic::AtomicU64,
}

/// Engine configuration.
#[derive(Clone)]
pub struct EngineConfig {
    /// Durable layer configuration.
    pub durable: DurableConfig,
    /// Queue capacity of each commit-stream subscription (ADR 0003).
    pub stream_capacity: usize,
    /// Rows per column segment block (Phase 4).
    pub block_rows: usize,
    /// Records a maintenance step applies per representation. Unused since Phase 11 (every
    /// representation is synchronous; handover catch-ups take `work_batch` records); kept for
    /// configuration compatibility.
    pub pump_batch: usize,
    /// Runs the maintenance task in the background; `None` means callers run `maintain()`.
    pub executor: Option<std::sync::Arc<dyn Executor>>,
    /// **Test only:** names of tables whose authority is the append-only columnar test
    /// authority (Phase 8), which supports inserts only. Not persisted: reopening a database
    /// must pass the same list.
    pub columnar_tables: Vec<String>,
    /// Phase 15: names of tables created column-primary under `RowStorage::Lsm` (mixed
    /// databases); `Unsupported` under `RowStorage::Reference`. A name in `columnar_tables`
    /// wins. Persisted in the catalog (unlike `columnar_tables`): reopening needs no list.
    pub column_primary_tables: Vec<String>,
    /// Records lock wait and hold times per lock class (ADR 0019; measurement only). Off by
    /// default: recording costs about 9 % of saturated commit throughput (Phase 8 review);
    /// the bench turns it on explicitly.
    pub lock_stats: bool,
    /// **Test only:** the recent-change table's minimum prune budget per commit (default
    /// 1 024, ADR 0019); tests lower it so prunes stop inside a commit's entries.
    #[doc(hidden)]
    pub conflict_prune_batch: usize,
    /// **Test only:** the batch size of every bounded operation (chunked reads, GC steps,
    /// prunes, checkpoint reads; default [`locks::WORK_BOUND`], ADR 0019); tests lower it.
    #[doc(hidden)]
    pub work_batch: usize,
    /// Snapshot age limits (ADR 0017).
    pub pin_policy: PinPolicy,
    /// Monotonic time for pin ages and timeouts (ADR 0017 clock seam); tests pass a
    /// [`SimClock`].
    pub clock: std::sync::Arc<dyn Clock>,
    /// **Test only:** skips the insert-time uniqueness check and the reference authority's
    /// apply checks, so a test can commit a record that breaks a row-level rule (the shadow
    /// validator test, Phase 10 spec).
    #[doc(hidden)]
    pub break_uniqueness: bool,
    /// **Test only:** panics inside that representation's synchronous apply of that commit,
    /// after half of its mutations were appended (Phase 11 spec, "Failure semantics"); the
    /// representation is disconnected and rebuilt, the commit succeeds. At a timestamp that
    /// recovery replays into a loaded representation (Phase 14), the replay apply panics and
    /// the representation is rebuilt instead of attached ("replay panic"). Requires `panic =
    /// "unwind"` (the workspace default): under `abort` a representation panic aborts the
    /// process and recovery rebuilds the representation.
    #[doc(hidden)]
    pub inject_rep_panic: Option<(RepId, Timestamp)>,
    /// **Test only:** panics inside the authority apply of that commit, which poisons the
    /// engine (ADR 0016: only an authority failure poisons).
    #[doc(hidden)]
    pub inject_authority_panic: Option<Timestamp>,
    /// How long a forced query waits for a representation being rebuilt after a failure to
    /// re-attach before it returns `NotCovered` (default 100 ms, clock seam; ADR 0016
    /// amendment 8).
    pub reattach_wait: std::time::Duration,
    /// Backoff before the `k`-th consecutive rebuild attempt of a representation:
    /// `rebuild_backoff × 2^(k−1)` (default 10 ms, clock seam).
    pub rebuild_backoff: std::time::Duration,
    /// Consecutive failed attempts (disconnects, build panics) after which a representation
    /// is `Failed` until a rebuild request or a reopen (default 5).
    pub max_rebuilds: u32,
    /// The longest a committer waits for a maintenance install (handover attach, follower
    /// registration) that is waiting for the commit mutex (default 2 ms, clock seam; ADR 0016
    /// amendment 10).
    pub maintenance_priority_wait: std::time::Duration,
    /// **Test only:** distinct values one index may intern over its lifetime (default and
    /// maximum `u32::MAX − 1`, Phase 11 spec `ValueCodes`); exceeding it is a failed apply,
    /// which disconnects the index (or a failed build).
    #[doc(hidden)]
    pub max_index_codes: u32,
    /// The tiered merge policy of projection delta runs (Phase 11 spec, "Delta log").
    pub run_merge_policy: nexdb_column::RunMergePolicy,
    /// A projection is compacted without a request once its delta holds more than
    /// `max(compaction_threshold, segment rows / 8)` entries, at least half of them at or
    /// below the version horizon (default 16 × 1 024; `usize::MAX` disables it).
    pub compaction_threshold: usize,
    /// **Test only:** read-error injection for one table ([`testing::ReadFaults`], Phase 13b
    /// item 1); `None` (the default) injects nothing.
    #[doc(hidden)]
    pub read_faults: Option<std::sync::Arc<testing::ReadFaults>>,
    /// How new tables store their rows (Phase 13b; default [`RowStorage::Lsm`] since item 7).
    /// A database's existing tables keep their kind (mixed databases).
    pub row_storage: RowStorage,
    /// LSM settings (Phase 13b).
    pub lsm: LsmConfig,
    /// **Measurement only:** load persisted projections and indexes at recovery (default
    /// `true`, Phase 14). `false` treats every derived entry as `rebuild-required`: every
    /// representation is rebuilt through the handover after open (exit criterion 3's
    /// comparison).
    ///
    /// **Destructive** (code review of item 6, L6): when the open replays a WAL tail (or
    /// otherwise re-persists), the re-persist installs every representation as
    /// `rebuild-required` and retires its persisted file, and without a re-persist the first
    /// checkpoint after the rebuild replaces it; a later open with `true` finds no file to load
    /// until the rebuilt representations are persisted again.
    #[doc(hidden)]
    pub load_representations: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            durable: DurableConfig::default(),
            stream_capacity: 65_536,
            block_rows: 1_024,
            pump_batch: 1_024,
            executor: None,
            columnar_tables: Vec::new(),
            column_primary_tables: Vec::new(),
            lock_stats: false,
            conflict_prune_batch: conflict::PRUNE_BATCH,
            work_batch: locks::WORK_BOUND,
            pin_policy: PinPolicy::default(),
            clock: std::sync::Arc::new(SystemClock::new()),
            break_uniqueness: false,
            inject_rep_panic: None,
            inject_authority_panic: None,
            reattach_wait: std::time::Duration::from_millis(100),
            rebuild_backoff: std::time::Duration::from_millis(10),
            max_rebuilds: 5,
            maintenance_priority_wait: std::time::Duration::from_millis(2),
            max_index_codes: u32::MAX - 1,
            run_merge_policy: nexdb_column::RunMergePolicy::default(),
            compaction_threshold: 16 * locks::WORK_BOUND,
            read_faults: None,
            row_storage: RowStorage::default(),
            lsm: LsmConfig::default(),
            load_representations: true,
        }
    }
}

impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineConfig")
            .field("durable", &self.durable)
            .field("stream_capacity", &self.stream_capacity)
            .field("block_rows", &self.block_rows)
            .field("pump_batch", &self.pump_batch)
            .field("executor", &self.executor.is_some())
            .field("columnar_tables", &self.columnar_tables)
            .field("column_primary_tables", &self.column_primary_tables)
            .field("lock_stats", &self.lock_stats)
            .field("conflict_prune_batch", &self.conflict_prune_batch)
            .field("work_batch", &self.work_batch)
            .field("pin_policy", &self.pin_policy)
            .field("clock", &self.clock)
            .field("break_uniqueness", &self.break_uniqueness)
            .field("inject_rep_panic", &self.inject_rep_panic)
            .field("inject_authority_panic", &self.inject_authority_panic)
            .field("reattach_wait", &self.reattach_wait)
            .field("rebuild_backoff", &self.rebuild_backoff)
            .field("max_rebuilds", &self.max_rebuilds)
            .field("maintenance_priority_wait", &self.maintenance_priority_wait)
            .field("max_index_codes", &self.max_index_codes)
            .field("run_merge_policy", &self.run_merge_policy)
            .field("compaction_threshold", &self.compaction_threshold)
            .field("read_faults", &self.read_faults)
            .field("row_storage", &self.row_storage)
            .field("lsm", &self.lsm)
            .field("load_representations", &self.load_representations)
            .finish()
    }
}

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

/// Which checkpoint a capture belongs to (Phase 14 decision table, code review of item 5b,
/// M1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckpointKind {
    /// `Engine::checkpoint`, the checkpoint task.
    Plain,
    /// `Engine::checkpoint_flushing`: every changed attached representation is written.
    Flushing,
    /// A stalled committer's help checkpoint (ADR 0014 amendment 12): no representation file
    /// is written ([`persist::decide_capture`]).
    Help,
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
    /// The engine state of a created or recovered database: the durable layer (its meta state
    /// at `visible_ts`), the checkpointer, the catalog history at `visible_ts`, every table's
    /// authority (opened, replayed and ended, or created), the lock statistics they record to.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        durable: Durable,
        checkpointer: Checkpointer,
        history: std::sync::Arc<CatalogHistory>,
        authorities: std::collections::BTreeMap<TableId, TableAuthority>,
        locks: std::sync::Arc<locks::LockStats>,
        mut config: EngineConfig,
        vfs: std::sync::Arc<dyn Vfs>,
        lsm_env: std::sync::Arc<lsm::LsmEnv>,
        recovered: loaded::Recovered,
    ) -> Self {
        let loaded::Recovered {
            states,
            attach,
            last_mutation,
        } = recovered;
        let mut lsm_tables = std::collections::BTreeMap::new();
        let mut authorities: std::collections::BTreeMap<TableId, std::sync::Arc<dyn Authority>> =
            authorities
                .into_iter()
                .map(|(id, t)| {
                    if let Some(l) = t.lsm {
                        lsm_tables.insert(id, l);
                    }
                    (id, t.authority)
                })
                .collect();
        let meta = durable.meta().clone();
        let recovery = durable.recovery_report().clone();
        let wal_appended = durable.appended_counter();
        // The LSM authorities measure the WAL they hold back on this open's counter (work
        // item 9); every open builds its own environment.
        // A reused environment would measure against another open's WAL positions (rule A's
        // bound): an invariant violation, so a hard check in every build (code review of
        // item 9, L3). Every open path builds a fresh environment.
        let fresh = lsm_env.wal.set(wal_appended.clone()).is_ok();
        assert!(fresh, "an LSM environment serves one engine open");
        let progress = lsm_env.progress.clone();
        let clock_wake: std::sync::Arc<dyn Fn() + Send + Sync> =
            std::sync::Arc::new(move || progress.bump());
        config
            .clock
            .on_advance(std::sync::Arc::downgrade(&clock_wake));
        debug_assert_eq!(
            history.version_at(meta.visible_ts),
            meta.catalog_version,
            "the history follows the catalog"
        );
        // The catalog in DDL order, with the versions and timestamps of the history.
        let mut store = Store::default();
        for r in history.records() {
            match &r.change {
                CatalogChange::CreateTable(def) => {
                    let authority = authorities
                        .remove(&def.id)
                        .expect("engine bug: a table of the history has no authority");
                    let entry = CatalogEntry {
                        commit_ts: r.commit_ts,
                        version: r.catalog_version,
                        def: def.clone(),
                    };
                    store.add_table(entry, authority);
                }
                CatalogChange::CreateProjection(def) => {
                    store.catalog.add_projection(ProjectionEntry {
                        commit_ts: r.commit_ts,
                        version: r.catalog_version,
                        def: def.clone(),
                    });
                }
                CatalogChange::CreateIndex(def) => store.catalog.add_index(IndexEntry {
                    commit_ts: r.commit_ts,
                    version: r.catalog_version,
                    def: def.clone(),
                }),
                // Phase 16: the table's definition from this record on.
                CatalogChange::AlterTable { table, .. } => {
                    let (def, _) = history
                        .table_at(*table, r.commit_ts)
                        .expect("engine bug: an altered table of the history");
                    store.catalog.add_table(CatalogEntry {
                        commit_ts: r.commit_ts,
                        version: r.catalog_version,
                        def: def.clone(),
                    });
                }
                other => unreachable!("engine bug: catalog change {other:?} has no engine form"),
            }
        }
        debug_assert!(
            authorities.is_empty(),
            "every authority is a table of the history"
        );
        // Phase 14 recovery step 7 (code review of item 5a, M1): the tables' last-mutation
        // timestamps start at the last replayed commit that mutated them, before any storage
        // task, checkpoint or `RepPersist` exists.
        for (table, ts) in last_mutation {
            store.set_last_mutation(table, ts);
        }
        // Recovery's re-persist is done (or the database was just created): durable flush
        // installs may start (Phase 13b, review 13b-3.2).
        for l in lsm_tables.values() {
            l.start_storage();
        }
        let visible = meta.visible_ts.get();
        let next_txn = meta.next_txn_id.get();
        // The shared states recovery created (the loaded writers hold them), and new ones for
        // representations created in the replayed tail (or every one after `create`).
        let loaded::RepStates {
            projections: mut recovered_projections,
            indexes: mut recovered_indexes,
            sync_stats,
            index_stats,
        } = states;
        let mut projections = std::collections::BTreeMap::new();
        for (def, _) in meta.projections.values() {
            let table = &meta.tables[&def.table].def;
            let shared = recovered_projections.remove(&def.id).unwrap_or_else(|| {
                std::sync::Arc::new(projection::ProjectionShared::new(def.clone(), table))
            });
            projections.insert(def.id, shared);
        }
        let indexes = meta
            .indexes
            .values()
            .map(|(def, _)| {
                let shared = recovered_indexes.remove(&def.id).unwrap_or_else(|| {
                    let table = &meta.tables[&def.table].def;
                    Arc::new(index::IndexShared::new(
                        def.clone(),
                        table.default_of(def.column).clone(),
                    ))
                });
                (def.id, shared)
            })
            .collect();
        let inject_rep_panic = config.inject_rep_panic;
        // Phase 14 recovery step 7 (P4, ADR 0016 note): every loaded writer is attached before
        // anything can commit, in the Phase 11 attach order (root → `Attached` → `applied =
        // visible_ts`), with its `RepPersist` describing its entry in the current manifest
        // (`replay_wal = 0`, the current epoch); no subscription, no catch-up.
        let mut sync = synchronous::SyncReps::new(inject_rep_panic);
        for (mut writer, persisted) in attach {
            let control = writer.control();
            control.persist.set(persist::PersistState {
                epoch: control.epoch(),
                ..persisted
            });
            writer.attach(&locks, &mut sync.retired, meta.visible_ts);
            sync.insert(writer);
        }
        drop(sync.take_retired());
        let background = AtomicBool::new(config.executor.is_some());
        let executor = config.executor.take();
        let maintenance = meta
            .projections
            .keys()
            .map(|p| RepId::Projection(*p))
            .chain(meta.indexes.keys().map(|i| RepId::Index(*i)))
            .map(|rep| (rep, std::sync::Arc::default()))
            .collect();
        Self {
            config,
            executor,
            weak: std::sync::Weak::new(),
            tasks: std::sync::Mutex::new(Some(std::collections::BTreeMap::new())),
            maintenance: std::sync::Mutex::new(maintenance),
            projections: RwLock::new(projections),
            projection_stats: ProjectionStats::default(),
            indexes: RwLock::new(indexes),
            index_stats,
            sync_stats,
            anatomy: anatomy::AnatomyStats::default(),
            maintenance_waiting: std::sync::atomic::AtomicUsize::new(0),
            priority_gate: (std::sync::Mutex::new(()), std::sync::Condvar::new()),
            background,
            commit: std::sync::Mutex::new(CommitSection {
                durable,
                conflicts: conflict::ConflictTable::default(),
                subscriptions: Vec::new(),
                sync,
                history,
            }),
            checkpoint_run: std::sync::Mutex::new(()),
            manifest: std::sync::Mutex::new(checkpointer),
            vfs,
            checkpoint_hook: std::sync::Mutex::new(None),
            poisoned: AtomicBool::new(false),
            visible_ts: AtomicU64::new(visible),
            conflict_horizon: AtomicU64::new(0),
            version_horizon: AtomicU64::new(0),
            store: RwLock::new(store),
            registry: SnapshotRegistry::with_locks(locks.clone()),
            gc: std::sync::Mutex::new(()),
            retention: RetentionCounters::default(),
            locks,
            next_txn_id: AtomicU64::new(next_txn),
            recovery,
            lsm_env,
            lsm_tables: std::sync::RwLock::new(lsm_tables),
            storage_tasks: std::sync::Mutex::new(Some(std::collections::BTreeMap::new())),
            wal_appended,
            checkpoint_wal_mark: std::sync::atomic::AtomicU64::new(0),
            capture_steps: std::sync::atomic::AtomicU64::new(0),
            capture_probe: CaptureProbeCell::default(),
            _clock_wake: clock_wake,
        }
    }

    /// What the recovery that opened the engine found and did (default after `create`):
    /// replayed records, torn tail, re-persist, upgrade, orphans, and the loss of a
    /// `StopBefore` recovery ([`RecoveryReport::truncated`]).
    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.recovery
    }

    /// Constructs the authority of a table (the only place that names an authority type),
    /// by the storage kind its definition records: an LSM authority for
    /// [`TableStorage::Lsm`](nexdb_core::TableStorage), else the columnar test authority if
    /// `config.columnar_tables` names the table, else the reference authority. `component` is
    /// a full-state authority's installed manifest entry (`None` for a table without one; an
    /// LSM table is created without one).
    ///
    /// # Errors
    ///
    /// `Unsupported` for an LSM table under `RowStorage::Reference` (Phase 13b: a table created
    /// in a replayed tail keeps its kind, and the reference configuration cannot open it).
    pub(crate) fn new_authority(
        config: &EngineConfig,
        locks: &std::sync::Arc<locks::LockStats>,
        env: &std::sync::Arc<lsm::LsmEnv>,
        def: &TableDef,
        created_at: Timestamp,
        next_sequence: u64,
        component: Option<TableComponent>,
    ) -> Result<TableAuthority> {
        let name = def.name.clone();
        let (def, locks) = (def.clone(), locks.clone());
        if def.storage.is_lsm() {
            if config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&name));
            }
            let a = std::sync::Arc::new(
                LsmAuthority::new(
                    def,
                    created_at,
                    next_sequence,
                    &config.lsm,
                    env.clone(),
                    locks,
                )
                .with_batch(config.work_batch),
            );
            let authority: std::sync::Arc<dyn Authority> = a.clone();
            return Ok(TableAuthority {
                authority: testing::ReadFaults::wrap(config.read_faults.as_ref(), &name, authority),
                lsm: Some(a),
            });
        }
        let authority: std::sync::Arc<dyn Authority> = if config.columnar_tables.contains(&def.name)
        {
            std::sync::Arc::new(
                columnar::AppendOnlyColumnar::new(def, created_at, next_sequence, locks)
                    .with_batch(config.work_batch)
                    .with_component(component),
            )
        } else {
            std::sync::Arc::new(
                RefAuthority::new(def, created_at, next_sequence, locks)
                    .with_batch(config.work_batch)
                    .with_apply_checks(!config.break_uniqueness)
                    .with_component(component),
            )
        };
        Ok(TableAuthority {
            authority: testing::ReadFaults::wrap(config.read_faults.as_ref(), &name, authority),
            lsm: None,
        })
    }

    /// Recovery (Phase 13a spec, "Authority trait", `open`): the authority of a table whose
    /// component is `component`. A full-state entry (13a's `CreateTable` records have
    /// `kind_version` 1: the reference authority, or the columnar test authority for a table
    /// `config.columnar_tables` names) streams its rows from its `.tbl` file
    /// ([`TableFileReader`]: file and row checks, `body_crc` before the authority is returned),
    /// or takes them from `legacy` (an upgraded P0 table, whose synthesized entry has no file);
    /// coverage `[replay_from, replay_from]`, `next_sequence` from the entry, `component()` the
    /// entry. An LSM entry (Phase 13b) opens every run it names.
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` naming the file and the check (a duplicate primary key included);
    /// for an LSM entry `StorageCorrupted` naming the run, and `Unsupported` under
    /// `RowStorage::Reference`; I/O errors.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_authority(
        config: &EngineConfig,
        locks: &std::sync::Arc<locks::LockStats>,
        env: &std::sync::Arc<lsm::LsmEnv>,
        def: &TableDef,
        created_at: Timestamp,
        component: &TableComponent,
        legacy: Option<std::collections::BTreeMap<nexdb_core::RowId, (Timestamp, nexdb_core::Row)>>,
        vfs: &dyn Vfs,
        names: &[String],
    ) -> Result<TableAuthority> {
        let entry = match component {
            TableComponent::FullState(e) => *e,
            TableComponent::Lsm(e) => {
                if config.row_storage == RowStorage::Reference {
                    return Err(lsm_unsupported(&def.name));
                }
                if !def.storage.is_lsm() {
                    return Err(component_mismatch(def, "an LSM"));
                }
                let a = std::sync::Arc::new(
                    LsmAuthority::open(
                        def.clone(),
                        created_at,
                        e,
                        &config.lsm,
                        env.clone(),
                        locks.clone(),
                    )?
                    .with_batch(config.work_batch),
                );
                let authority: std::sync::Arc<dyn Authority> = a.clone();
                return Ok(TableAuthority {
                    authority: testing::ReadFaults::wrap(
                        config.read_faults.as_ref(),
                        &def.name,
                        authority,
                    ),
                    lsm: Some(a),
                });
            }
        };
        if def.storage.is_lsm() {
            // `Unsupported` first under a reference engine, as for an LSM entry.
            if config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&def.name));
            }
            return Err(component_mismatch(def, "a full-state"));
        }
        let (d, l) = (def.clone(), locks.clone());
        let at = entry.replay_from;
        let load = |load_row: &dyn Fn(nexdb_core::RowId, Timestamp, nexdb_core::Row) -> bool| {
            load_component_rows(&entry, def, created_at, legacy, vfs, names, load_row)
        };
        let authority: std::sync::Arc<dyn Authority> = if config.columnar_tables.contains(&def.name)
        {
            let a = columnar::AppendOnlyColumnar::new(d, created_at, entry.next_sequence, l)
                .with_batch(config.work_batch)
                .with_component(Some(component.clone()))
                .opened_at(at);
            load(&|id, ts, row| a.load_row(id, ts, row))?;
            std::sync::Arc::new(a)
        } else {
            let a = RefAuthority::new(d, created_at, entry.next_sequence, l)
                .with_batch(config.work_batch)
                .with_apply_checks(!config.break_uniqueness)
                .with_component(Some(component.clone()))
                .opened_at(at);
            load(&|id, ts, row| a.load_row(id, ts, row))?;
            std::sync::Arc::new(a)
        };
        Ok(TableAuthority {
            authority: testing::ReadFaults::wrap(config.read_faults.as_ref(), &def.name, authority),
            lsm: None,
        })
    }

    /// The typed LSM authority of `table`, if it is an LSM table.
    fn lsm_table(&self, table: TableId) -> Result<std::sync::Arc<LsmAuthority>> {
        self.lsm_tables
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&table)
            .cloned()
            .ok_or_else(|| Error::Unsupported {
                message: format!("table {table} is not an LSM table"),
            })
    }

    /// **Test only** (Phase 13b item 5's hooks; item 6's storage task drives the same steps):
    /// a commit-section step that freezes `table`'s active memtable at the last commit if it
    /// is non-empty. Returns whether it froze.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; `Poisoned`.
    #[doc(hidden)]
    pub fn lsm_freeze(&self, table: TableId) -> Result<bool> {
        let lsm = self.lsm_table(table)?;
        let Some(_section) = self.maintenance_section() else {
            return Err(Error::Poisoned);
        };
        Ok(lsm.freeze())
    }

    /// **Test only:** flushes `table`'s oldest frozen memtable to completion and installs it
    /// (durably if the table has a manifest entry, else in memory). Returns whether there was
    /// one.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; the flush's errors.
    #[doc(hidden)]
    pub fn lsm_flush(&self, table: TableId) -> Result<bool> {
        self.lsm_table(table)?.flush_oldest(&self.manifest)
    }

    /// **Test only:** runs one compaction of `table` (row tree first, else key tree) to
    /// completion. Returns whether one was installed.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table; the compaction's errors.
    #[doc(hidden)]
    pub fn lsm_compact(&self, table: TableId) -> Result<bool> {
        let lsm = self.lsm_table(table)?;
        if lsm.compact(nexdb_lsm::Tree::Rows, &self.manifest)? {
            return Ok(true);
        }
        lsm.compact(nexdb_lsm::Tree::Keys, &self.manifest)
    }

    /// **Measurement only** (Phase 13b work item 9, exit criterion 11): compacts every
    /// level-0 run of both trees of `table` into level 1 whatever the score, until level 0 of
    /// both trees is empty (a compaction in progress is finished first; a stale install is
    /// planned again). Returns whether a compaction was installed.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table that is not an LSM table, or with uninstalled runs or no
    /// entry while level 0 holds runs; the compactions' errors.
    #[doc(hidden)]
    pub fn lsm_drain_level0(&self, table: TableId) -> Result<bool> {
        let lsm = self.lsm_table(table)?;
        let rows = lsm.compact_level0(nexdb_lsm::Tree::Rows, &self.manifest)?;
        let keys = lsm.compact_level0(nexdb_lsm::Tree::Keys, &self.manifest)?;
        Ok(rows || keys)
    }

    /// **Test only:** allocates (and discards) the ids left in the durable id lease, so the
    /// next allocation extends it (a lease extension inside a flush or compaction; Phase 13b
    /// item 7). Returns how many it used. The ids name no file (gaps are allowed).
    ///
    /// # Errors
    ///
    /// An allocation's error.
    #[doc(hidden)]
    pub fn use_up_file_id_lease(&self) -> Result<u64> {
        let (mut m, _rank) = lock_manifest(&self.manifest);
        let n = m.lease_remaining();
        for _ in 0..n {
            m.allocate()?;
        }
        Ok(n)
    }

    /// **Measurement only:** the LSM block cache's counters (hits, misses, evictions, held
    /// bytes, Bloom filter probes; Phase 13b exit criterion 9).
    pub fn lsm_cache_stats(&self) -> nexdb_lsm::cache::CacheStats {
        self.lsm_env.cache.stats()
    }

    /// **Test only:** the LSM counters of `table` (`None`: not an LSM table).
    #[doc(hidden)]
    pub fn lsm_status(&self, table: TableId) -> Option<LsmStatus> {
        self.lsm_table(table).ok().map(|l| l.status())
    }

    /// **Test only:** the run files the published root of `table` names.
    #[doc(hidden)]
    pub fn lsm_run_ids(&self, table: TableId) -> Vec<nexdb_log::files::FileId> {
        self.lsm_table(table)
            .map(|l| l.run_ids().into_iter().collect())
            .unwrap_or_default()
    }

    /// **Test only:** a hook run inside `table`'s `installed` between the `Version` build and
    /// the root swap (manifest mutex held).
    #[doc(hidden)]
    pub fn set_lsm_install_hook(
        &self,
        table: TableId,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<()> {
        self.lsm_table(table)?.set_install_hook(hook);
        Ok(())
    }

    /// **Test only:** a hook run by every flush of `table` after its job finished (its runs
    /// written), before its install takes the manifest mutex.
    #[doc(hidden)]
    pub fn set_lsm_flush_hook(
        &self,
        table: TableId,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<()> {
        self.lsm_table(table)?.set_flush_hook(hook);
        Ok(())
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

    /// The batch size of bounded operations (`EngineConfig::work_batch`).
    pub(crate) fn work_batch(&self) -> usize {
        self.config.work_batch.max(1)
    }

    /// **Measurement only:** resets the maxima of the lock statistics and of [`SyncStats`], so
    /// a measurement window (the latency run) reports its own maxima.
    #[doc(hidden)]
    pub fn reset_maxima(&self) {
        self.locks.reset_maxima();
        self.sync_stats.reset_maxima();
    }

    /// **Measurement only:** the commit-section anatomy of the window since the previous call
    /// (or since open): its longest hold taken apart into pipeline phases, each phase's
    /// maximum and each section kind's longest hold (Phase 13b item 2a). Empty with lock
    /// statistics off.
    pub fn take_anatomy_window(&self) -> anatomy::AnatomyWindow {
        self.anatomy.take_window()
    }

    /// Per lock class: hold-time histogram, maximum hold, maximum work per hold, and wait
    /// times (ADR 0019; all zero with `EngineConfig::lock_stats` off).
    pub fn lock_stats(&self) -> Vec<(LockClass, LockStatsSnapshot)> {
        self.locks.snapshot()
    }

    /// Durations of the WAL's `sync_data` calls since open (measurement; Phase 10 spec,
    /// "Group commit decision"). Takes the commit mutex; `None` if it is poisoned.
    pub fn wal_sync_stats(&self) -> Option<nexdb_log::wal::SyncStats> {
        Some(self.commit_section()?.durable.wal_sync_stats().clone())
    }

    /// **Test only:** the rows and keys in the recent-change table (ADR 0017). Takes the
    /// commit mutex; `None` if it is poisoned.
    #[doc(hidden)]
    pub fn conflict_table_len(&self) -> Option<(usize, usize)> {
        Some(self.commit_section()?.conflicts.len())
    }

    /// Subscribes to the commit stream at the current snapshot: returns `Tb = visible_ts`, a pin
    /// at `Tb`, and a subscription whose first record is `Tb + 1`. Taken under the commit lock,
    /// so no record is published between choosing `Tb` and registering (ADR 0003); with
    /// maintenance priority, so a handover cannot starve before its build starts.
    pub fn subscribe_at_current(
        &self,
    ) -> Result<(Timestamp, SnapshotPin, std::sync::Arc<Subscription>)> {
        let Some(mut section) = self.maintenance_section() else {
            return Err(Error::Poisoned);
        };
        let pin = SnapshotRegistry::pin_current(
            &self.registry,
            &self.visible_ts,
            PinKind::Maintenance(MaintenancePurpose::Build),
            &*self.config.clock,
        );
        let sub = std::sync::Arc::new(Subscription::with_locks(
            self.config.stream_capacity,
            self.locks.clone(),
        ));
        section.subscriptions.push(sub.clone());
        Ok((pin.ts(), pin, sub))
    }

    /// One maintenance round without an executor: advances every projection (Phase 4) and
    /// index (Phase 5), each under its own maintenance mutex; a representation another caller
    /// (or its task) is maintaining is skipped. The only code that changes a projection's
    /// structure or sets index bits.
    pub fn maintain(&self) -> Step {
        let mut progress = false;
        for rep in self.rep_ids() {
            progress |= self.maintain_one(rep) == Step::Progress;
        }
        // Phase 13b: one step of each storage task and of the checkpoint task.
        let lsm = self.lsm_list();
        for table in &lsm {
            progress |= self.storage_step(table) == Step::Progress;
        }
        if !lsm.is_empty() {
            progress |= self.checkpoint_step() == Step::Progress;
        }
        if progress { Step::Progress } else { Step::Idle }
    }

    /// One maintenance step of one representation (a task step, Phase 10 spec F4): `Idle` if
    /// another caller holds its maintenance mutex or nothing was to be done.
    pub fn maintain_one(&self, rep: RepId) -> Step {
        let Some(mutex) = self.rep_mutex(rep) else {
            return Step::Done; // unknown representation
        };
        let _rank = locks::ranked(locks::rank::MAINTENANCE);
        let _guard = match mutex.try_lock() {
            Ok(guard) => guard,
            // A panicked step leaves every state consistent under its own lock; keep going.
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Step::Idle,
        };
        self.maintain_locked(rep)
    }

    /// Like [`EngineInner::maintain_one`], but waits for a concurrent caller instead of
    /// returning `Idle`, so `Idle` always means a genuine step without progress.
    fn maintain_blocking(&self, rep: RepId) -> Step {
        let Some(mutex) = self.rep_mutex(rep) else {
            return Step::Done;
        };
        let _rank = locks::ranked(locks::rank::MAINTENANCE);
        let _guard = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.maintain_locked(rep)
    }

    /// One step of `rep`; the caller holds its maintenance mutex.
    fn maintain_locked(&self, rep: RepId) -> Step {
        let progress = match rep {
            RepId::Projection(p) => self
                .projection_state(p)
                .is_some_and(|state| self.maintain_projection(&state)),
            RepId::Index(i) => self
                .index_state(i)
                .is_some_and(|state| self.maintain_index(&state)),
        };
        if progress { Step::Progress } else { Step::Idle }
    }

    /// The maintenance mutex of `rep` (map lock: a leaf).
    fn rep_mutex(&self, rep: RepId) -> Option<std::sync::Arc<std::sync::Mutex<()>>> {
        self.maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&rep)
            .cloned()
    }

    /// Every representation, projections first (map lock: a leaf).
    fn rep_ids(&self) -> Vec<RepId> {
        self.maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    /// Registers a new representation's maintenance mutex (before it is published).
    fn add_rep(&self, rep: RepId) {
        self.maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(rep, std::sync::Arc::default());
    }

    /// Spawns the maintenance task of `rep` if there is an executor and the engine is not
    /// being dropped. A task step is `weak.upgrade().map_or(Done, |e| e.maintain_one(rep))`.
    fn spawn_task(&self, rep: RepId) {
        let Some(executor) = &self.executor else {
            return;
        };
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tasks) = tasks.as_mut() else {
            return; // stopped
        };
        let weak = self.weak.clone();
        let handle = executor.spawn(Box::new(move || {
            weak.upgrade().map_or(Step::Done, |e| e.maintain_one(rep))
        }));
        tasks.insert(rep, handle);
    }

    /// Spawns the storage task of LSM table `table` (and the checkpoint task with the first
    /// LSM table) if there is an executor and the engine is not being dropped (Phase 13b).
    pub(crate) fn spawn_storage_task(&self, table: TableId) {
        let Some(executor) = &self.executor else {
            return;
        };
        let mut tasks = self
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tasks) = tasks.as_mut() else {
            return; // stopped
        };
        tasks.entry(StorageTask::Checkpoint).or_insert_with(|| {
            let weak = self.weak.clone();
            executor.spawn(Box::new(move || {
                weak.upgrade().map_or(Step::Done, |e| {
                    // A panicking checkpoint step ends the task: it is marked dead, and the
                    // storage tasks run the checkpoints it would have (agent code review of
                    // item 7).
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        e.checkpoint_step()
                    })) {
                        Ok(step) => step,
                        Err(panic) => {
                            e.lsm_env
                                .counters
                                .checkpoint_task_dead
                                .store(true, std::sync::atomic::Ordering::Release);
                            e.lsm_env.progress.bump();
                            std::panic::resume_unwind(panic)
                        }
                    }
                })
            }))
        });
        let weak = self.weak.clone();
        let handle = executor.spawn(Box::new(move || {
            weak.upgrade().map_or(Step::Done, |e| {
                e.lsm_of(table).map_or(Step::Done, |lsm| {
                    // A panicking step ends the task (the executor reports it); the table is
                    // marked so stalled committers help instead of waiting for a task that
                    // never runs again (agent code review of item 6).
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        e.storage_step(&lsm)
                    })) {
                        Ok(step) => step,
                        Err(panic) => {
                            lsm.mark_task_dead();
                            e.lsm_env.progress.bump();
                            std::panic::resume_unwind(panic)
                        }
                    }
                })
            })
        }));
        tasks.insert(StorageTask::Table(table), handle);
    }

    /// Stops and drains every maintenance and storage task (`Engine::drop`); no task is
    /// spawned after it.
    fn stop_tasks(&self) {
        let tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        for (_, mut task) in tasks.into_iter().flatten() {
            task.stop();
        }
        let storage = self
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        for (_, mut task) in storage.into_iter().flatten() {
            task.stop();
        }
    }

    /// Number of running maintenance tasks (tests).
    #[doc(hidden)]
    pub fn task_count(&self) -> usize {
        let storage = self
            .storage_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, std::collections::BTreeMap::len);
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, std::collections::BTreeMap::len)
            + storage
    }

    /// The WAL segment size in use (Phase 13b: capped at `LsmConfig::segment_cap` with LSM
    /// tables; every latency run records it, review 13b-2.6).
    pub fn wal_segment_size(&self) -> u64 {
        self.config.durable.segment_size
    }

    /// A projection's current coverage `[lower, applied]` (`None` while not attached).
    pub fn projection_coverage(&self, p: ProjectionId) -> Option<nexdb_core::SnapshotInterval> {
        self.projection_interval(p)?
    }

    /// Number of entries (versions) in a projection's delta log (Phase 7 measurements; 0
    /// while not attached).
    pub fn projection_delta_len(&self, p: ProjectionId) -> Option<usize> {
        let shared = self.projection_state(p)?;
        Some(
            shared
                .rep
                .attached_root(&self.locks)
                .map_or(0, |root| root.delta.version_count()),
        )
    }

    /// A projection's lifecycle state.
    pub fn projection_lifecycle(&self, p: ProjectionId) -> Option<Lifecycle> {
        Some(self.projection_state(p)?.rep.lifecycle())
    }

    /// Requests a rebuild of a projection (also clears `Failed`); its task rebuilds it through
    /// the handover. Not DDL.
    pub fn rebuild_projection(&self, p: ProjectionId) {
        if let Some(shared) = self.projection_state(p) {
            // Poisoned: nothing to rebuild for.
            let _ = self.request_sync_rebuild(RepId::Projection(p), &shared.rep);
        }
    }

    /// Run-wide projection counters.
    pub fn projection_stats(&self) -> &ProjectionStats {
        &self.projection_stats
    }

    /// An index's current coverage (`None` while not built).
    pub fn index_coverage(&self, i: IndexId) -> Option<nexdb_core::SnapshotInterval> {
        self.index_state(i)?.coverage(&self.locks)
    }

    /// An index's lifecycle state (Phase 11: synchronous).
    pub fn index_lifecycle(&self, i: IndexId) -> Option<Lifecycle> {
        Some(self.index_state(i)?.rep.lifecycle())
    }

    /// The number of rows in an index's dirty set D (`None` while not attached; measurement).
    pub fn index_dirty_len(&self, i: IndexId) -> Option<u64> {
        let root = self.index_state(i)?.rep.attached_root(&self.locks)?;
        Some(root.dirty.len())
    }

    /// **Measurement only:** rewrites projection `p` now at the version horizon GC last pruned
    /// the authorities at (a generation swap, Phase 11 spec), whatever the rewrite rule says;
    /// waits for its task's maintenance mutex. Returns whether the swap installed. The heavy
    /// latency run forces one every second.
    #[doc(hidden)]
    pub fn rewrite_projection(&self, p: ProjectionId) -> bool {
        let Some(shared) = self.projection_state(p) else {
            return false;
        };
        let Some(mutex) = self.rep_mutex(RepId::Projection(p)) else {
            return false;
        };
        let _rank = locks::ranked(locks::rank::MAINTENANCE);
        let _guard = mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let horizon = Timestamp::new(self.version_horizon.load(Ordering::Acquire));
        shared.rep.lifecycle() == Lifecycle::Attached
            && self.swap_projection(&shared, projection::SwapRequest::Rewrite(horizon))
    }

    /// Run-wide index counters.
    pub fn index_stats(&self) -> &IndexStats {
        &self.index_stats
    }

    /// Run-wide counters of the synchronous framework (Phase 11).
    pub fn sync_stats(&self) -> &SyncStats {
        &self.sync_stats
    }

    /// Resets an index (its writer leaves the commit section); maintenance rebuilds it through
    /// the handover; clears `Failed`. Not DDL.
    pub fn rebuild_index(&self, i: IndexId) {
        self.request_rebuild(i);
    }

    /// Requests a compaction of a projection; its task performs it at its next step
    /// (a generation swap at `max(version horizon, T0)`, Phase 11).
    pub fn compact(&self, p: ProjectionId) {
        self.request_compaction(p);
    }

    /// Waits until `ts` is covered by projection `p`. Returns `false` at once when `ts` is below
    /// the coverage lower bound (permanent), above `visible_ts`, or the engine is poisoned.
    /// Without an executor it runs maintenance itself, waiting for a concurrent caller.
    ///
    /// # Panics
    ///
    /// Without an executor, if maintenance stops making progress while `ts` is coverable: an
    /// engine bug.
    pub fn wait_for_coverage(
        &self,
        p: ProjectionId,
        ts: Timestamp,
        timeout: std::time::Duration,
    ) -> bool {
        self.wait_until_covered(
            RepId::Projection(p),
            || {
                // A `Failed` projection is not rebuilt until requested: not coverable (code
                // review of items 6 and 7, finding 4).
                self.projection_state(p)
                    .filter(|s| s.rep.lifecycle() != Lifecycle::Failed)
                    .map(|s| s.rep.coverage(&self.locks))
            },
            ts,
            timeout,
        )
    }

    /// [`EngineInner::wait_for_coverage`] for index `i`.
    ///
    /// # Panics
    ///
    /// As [`EngineInner::wait_for_coverage`].
    pub fn wait_for_index(&self, i: IndexId, ts: Timestamp, timeout: std::time::Duration) -> bool {
        self.wait_until_covered(
            RepId::Index(i),
            || {
                // A `Failed` index is not rebuilt until requested: not coverable.
                self.index_state(i)
                    .filter(|s| s.rep.lifecycle() != Lifecycle::Failed)
                    .map(|s| s.coverage(&self.locks))
            },
            ts,
            timeout,
        )
    }

    /// `coverage` returns `None` for an unknown representation, else its coverage.
    fn wait_until_covered(
        &self,
        rep: RepId,
        coverage: impl Fn() -> Option<Option<nexdb_core::SnapshotInterval>>,
        ts: Timestamp,
        timeout: std::time::Duration,
    ) -> bool {
        let deadline = self.clock().now().saturating_add(timeout);
        let mut idle = 0;
        loop {
            if self.poisoned() || ts > self.visible_ts() {
                return false; // a future snapshot cannot be covered
            }
            let Some(coverage) = coverage() else {
                return false;
            };
            match coverage {
                Some(c) if c.contains(ts) => return true,
                Some(c) if ts < c.lower => return false,
                _ => {}
            }
            if self.background.load(Ordering::Acquire) {
                if self.clock().now() >= deadline {
                    return false;
                }
                std::thread::yield_now();
                continue;
            }
            match self.maintain_blocking(rep) {
                Step::Idle if self.backing_off(rep) => {
                    // A rebuild waits for its backoff (clock seam): idle until then.
                    if self.clock().now() >= deadline {
                        return false;
                    }
                    std::thread::yield_now();
                }
                Step::Idle => {
                    idle += 1;
                    assert!(
                        idle < 3,
                        "{rep:?} cannot cover {ts} although maintenance is idle"
                    );
                }
                _ => idle = 0,
            }
        }
    }

    /// Whether `rep`'s next rebuild attempt waits for its backoff deadline.
    fn backing_off(&self, rep: RepId) -> bool {
        let backoff = |ctl: &root::RepControl| {
            ctl.lifecycle() == Lifecycle::Registered
                && ctl.rebuilds() > 0
                && self.clock().now() < ctl.retry_at()
        };
        match rep {
            RepId::Projection(p) => self
                .projection_state(p)
                .is_some_and(|s| backoff(s.rep.control())),
            RepId::Index(i) => self
                .index_state(i)
                .is_some_and(|s| backoff(s.rep.control())),
        }
    }

    /// The last published commit timestamp.
    pub fn visible_ts(&self) -> Timestamp {
        Timestamp::new(self.visible_ts.load(Ordering::Acquire))
    }

    /// Whether a commit failure poisoned the engine.
    pub fn poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire) || self.commit.is_poisoned()
    }

    /// Begins a read-write transaction at the current snapshot (ADR 0017).
    pub fn begin(&self) -> Txn<'_> {
        let pin = SnapshotRegistry::pin_current(
            &self.registry,
            &self.visible_ts,
            PinKind::ReadWrite,
            &*self.config.clock,
        );
        let txn_id = TxnId::new(self.next_txn_id.fetch_add(1, Ordering::Relaxed));
        Txn::new(self, pin, txn_id)
    }

    /// Begins a read-only transaction at the current snapshot (ADR 0017): it holds only the
    /// version horizon, rejects writes and never takes the commit mutex.
    pub fn begin_read_only(&self) -> Txn<'_> {
        let pin = SnapshotRegistry::pin_current(
            &self.registry,
            &self.visible_ts,
            PinKind::ReadOnly,
            &*self.config.clock,
        );
        Txn::new(self, pin, TxnId::ZERO)
    }

    /// A read-only transaction at a historical timestamp, pinned while it lives. `ts` must be
    /// at or above the version horizon.
    pub fn read_at(&self, ts: Timestamp) -> Result<ReadTxn<'_>> {
        let pin = SnapshotRegistry::pin_at(
            &self.registry,
            ts,
            &self.visible_ts,
            PinKind::ReadOnly,
            &*self.config.clock,
        )?;
        Ok(Txn::new(self, pin, TxnId::ZERO))
    }

    /// Both GC horizons, computed now (ADR 0017).
    pub fn horizons(&self) -> Horizons {
        self.registry.horizons(
            &self.visible_ts,
            self.clock().now(),
            self.config.pin_policy.read_write_limit,
        )
    }

    /// The version horizon (the oldest pin of any kind, or `visible_ts`).
    pub fn horizon(&self) -> Timestamp {
        self.horizons().version
    }

    /// The oldest pin age and the pin count per kind and maintenance purpose (ADR 0017).
    pub fn pin_ages(&self) -> PinAges {
        self.registry.ages(self.clock().now())
    }

    /// The engine's clock (ADR 0017 clock seam).
    pub(crate) fn clock(&self) -> &dyn Clock {
        &*self.config.clock
    }

    /// The coverage of a table's authority.
    pub fn coverage(&self, table: TableId) -> Option<nexdb_core::SnapshotInterval> {
        Some(self.authority(table)?.coverage())
    }

    /// Number of live commit-stream subscriptions (tests: cancelled ones are dropped on the next
    /// publish).
    pub fn subscription_count(&self) -> usize {
        self.commit_section().map_or(0, |s| s.subscriptions.len())
    }

    /// Number of pinned snapshots.
    pub fn pin_count(&self) -> usize {
        self.registry.pin_count()
    }

    /// Creates a table (auto-commit DDL).
    pub fn create_table(&self, input: TableDefInput) -> Result<(TableId, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        // One store read for the id, version and name check (the commit lock keeps them stable).
        let (def, version) = {
            let store = self.store_read();
            let id = TableId::new(u32::try_from(store.catalog.table_count()).map_err(|_| {
                Error::InvalidSchema {
                    message: "too many tables".to_owned(),
                }
            })?);
            // Chosen at creation from the configuration (Phase 13b, review 13b-3.3); the
            // columnar test authority's tables stay full-state.
            // Phase 15: column-primary under `RowStorage::Column` or by name.
            let storage = if self.config.columnar_tables.contains(&input.name) {
                nexdb_core::TableStorage::Reference
            } else if self.config.row_storage == RowStorage::Column
                || self.config.column_primary_tables.contains(&input.name)
            {
                nexdb_core::TableStorage::Column
            } else if self.config.row_storage == RowStorage::Lsm {
                nexdb_core::TableStorage::Lsm
            } else {
                nexdb_core::TableStorage::Reference
            };
            let def = TableDef {
                id,
                name: input.name,
                columns: input.columns,
                primary_key: input.primary_key,
                storage,
                evolution: Default::default(),
            };
            def.validate()?;
            if store.catalog.tables.iter().any(|e| e.def.name == def.name) {
                return Err(Error::TableExists { name: def.name });
            }
            // A column-primary name under a reference engine, after the schema and name checks
            // (code review of Phase 15 item 2a).
            if def.storage.is_lsm() && self.config.row_storage == RowStorage::Reference {
                return Err(lsm_unsupported(&def.name));
            }
            (def, store.catalog.latest_catalog_version().next())
        };
        let id = def.id;
        let commit_ts = section.durable.meta().visible_ts.next();
        let record = CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateTable(def.clone()),
        };
        match section.durable.commit(&Record::Catalog(record)) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated create_table: {e}"),
        }
        let published = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateTable(def.clone()),
        });
        section.push_history(&published);
        let TableAuthority { authority, lsm } = Self::new_authority(
            &self.config,
            &self.locks,
            &self.lsm_env,
            &def,
            commit_ts,
            0,
            None,
        )
        .expect("the configuration chose the table's storage kind");
        let is_lsm = lsm.is_some();
        if let Some(lsm) = lsm {
            lsm.start_storage();
            self.lsm_tables
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id, lsm);
        }
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        apply_ddl_and_publish(
            &self.locks,
            &self.store,
            &self.visible_ts,
            commit_ts,
            |store| {
                store.add_table(
                    CatalogEntry {
                        commit_ts,
                        version,
                        def,
                    },
                    authority,
                );
            },
            || {
                section.sync.advance(commit_ts);
                section.publish(&published);
            },
        );
        drop(section);
        if is_lsm {
            self.spawn_storage_task(id);
        }
        Ok((id, commit_ts))
    }

    /// Creates a column projection of a table (auto-commit DDL, ADR 0007/0012).
    pub fn create_projection(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
    ) -> Result<(ProjectionId, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (def, version) = {
            let store = self.store_read();
            let latest = store.catalog.latest_catalog_version();
            let table_def = store.catalog.table_def(latest, table)?;
            let id = ProjectionId::new(u32::try_from(store.catalog.projections.len()).map_err(
                |_| Error::InvalidSchema {
                    message: "too many projections".to_owned(),
                },
            )?);
            let def = ProjectionDef {
                id,
                name: name.to_owned(),
                table,
                columns,
            };
            def.validate(table_def)?;
            if store
                .catalog
                .projections
                .iter()
                .any(|e| e.def.name == def.name)
            {
                return Err(Error::TableExists { name: def.name });
            }
            (def, latest.next())
        };
        let commit_ts = section.durable.meta().visible_ts.next();
        let record = CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateProjection(def.clone()),
        };
        match section.durable.commit(&Record::Catalog(record)) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => {
                panic!("engine bug: durable layer rejected a validated create_projection: {e}")
            }
        }
        let id = def.id;
        let state = projection::ProjectionShared::new(
            def.clone(),
            &self
                .store_read()
                .catalog
                .table_def(version, def.table)
                .cloned()
                .expect("validated table"),
        );
        let published = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateProjection(def.clone()),
        });
        section.push_history(&published);
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        apply_ddl_and_publish(
            &self.locks,
            &self.store,
            &self.visible_ts,
            commit_ts,
            |store| {
                store.catalog.add_projection(ProjectionEntry {
                    commit_ts,
                    version,
                    def,
                })
            },
            || {
                // Inserted before publication, so a snapshot that sees the projection finds it.
                write(&self.projections).insert(id, std::sync::Arc::new(state));
                section.sync.advance(commit_ts);
                section.publish(&published);
            },
        );
        drop(section);
        self.add_rep(RepId::Projection(id));
        self.spawn_task(RepId::Projection(id));
        Ok((id, commit_ts))
    }

    /// Phase 16 (ADR 0020): adds a column with a default (auto-commit DDL): rows stored before
    /// read `default` in it. Returns the new slot and the commit timestamp.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` (name empty or taken among live columns, a default of another type or
    /// `Null` for a NOT NULL column), `UnknownTable`, `Unsupported` for a table of
    /// `columnar_tables`, `Poisoned`, `CommitOutcomeUnknown`.
    pub fn add_column(
        &self,
        table: TableId,
        column: ColumnDef,
        default: Value,
    ) -> Result<(ColumnId, Timestamp)> {
        let change = nexdb_core::SchemaChange::AddColumn { column, default };
        let (def, ts) = self.alter_table(table, change)?;
        let c = ColumnId::new(u16::try_from(def.columns.len() - 1).expect("slot count fits u16"));
        Ok((c, ts))
    }

    /// Phase 16: renames a live column (auto-commit DDL; running writers are not affected).
    ///
    /// # Errors
    ///
    /// As [`Engine::add_column`]; `InvalidSchema` for a dropped or unknown slot.
    pub fn rename_column(&self, table: TableId, column: ColumnId, name: &str) -> Result<Timestamp> {
        let change = nexdb_core::SchemaChange::RenameColumn {
            column,
            name: name.to_owned(),
        };
        self.alter_table(table, change).map(|(_, ts)| ts)
    }

    /// Phase 16: drops a live column other than the primary key (auto-commit DDL): it reads
    /// `Null` and leaves names and `SELECT *` from the commit on; LSM compactions remove its
    /// data once no older snapshot can read it.
    ///
    /// # Errors
    ///
    /// As [`Engine::rename_column`]; `ColumnInUse` if a projection or an index references it.
    pub fn drop_column(&self, table: TableId, column: ColumnId) -> Result<Timestamp> {
        self.alter_table(table, nexdb_core::SchemaChange::DropColumn { column })
            .map(|(_, ts)| ts)
    }

    /// The three DDL calls of Phase 16: validates against the latest catalog, commits the
    /// `AlterTable` record and publishes the new definition, with the table's
    /// `schema_changed` before the commit timestamp becomes visible.
    fn alter_table(
        &self,
        table: TableId,
        change: nexdb_core::SchemaChange,
    ) -> Result<(TableDef, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let commit_ts = section.durable.meta().visible_ts.next();
        let (def, version, authority) = {
            let store = self.store_read();
            let latest = store.catalog.latest_catalog_version();
            let current = store.catalog.table_def(latest, table)?;
            if let nexdb_core::SchemaChange::AddColumn { .. } = &change {
                if self.config.columnar_tables.contains(&current.name) {
                    return Err(Error::Unsupported {
                        message: format!(
                            "table {:?}: ADD COLUMN on the columnar test authority",
                            current.name
                        ),
                    });
                }
                // Until memtable generations (Phase 16 item 2b), an LSM memtable has one
                // column per slot fixed at creation.
                if current.storage.is_lsm() {
                    return Err(Error::Unsupported {
                        message: format!("table {:?}: ADD COLUMN on an LSM table", current.name),
                    });
                }
            }
            if let nexdb_core::SchemaChange::DropColumn { column } = &change {
                // Until item 2b, a column run's format takes nullability from `ColumnDef`
                // only, so a dropped NOT NULL slot's `Null` would fail the writer.
                if current.storage == nexdb_core::TableStorage::Column {
                    return Err(Error::Unsupported {
                        message: format!(
                            "table {:?}: DROP COLUMN on a column-primary table",
                            current.name
                        ),
                    });
                }
                let projected = store
                    .catalog
                    .projections
                    .iter()
                    .any(|e| e.def.table == table && e.def.columns.contains(column));
                let indexed = store
                    .catalog
                    .indexes
                    .iter()
                    .any(|e| e.def.table == table && e.def.column == *column);
                if projected || indexed {
                    return Err(Error::ColumnInUse {
                        table,
                        column: *column,
                    });
                }
            }
            let version = latest.next();
            let def = current.evolve(&change, commit_ts, version.get())?;
            (def, version, store.authority(table).clone())
        };
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::AlterTable { table, change },
        });
        match section.durable.commit(&record) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated alter_table: {e}"),
        }
        section.push_history(&record);
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        let published = def.clone();
        apply_ddl_and_publish(
            &self.locks,
            &self.store,
            &self.visible_ts,
            commit_ts,
            |store| {
                store.catalog.add_table(CatalogEntry {
                    commit_ts,
                    version,
                    def: published,
                });
            },
            || {
                authority.schema_changed(&def);
                section.sync.advance(commit_ts);
                section.publish(&record);
            },
        );
        drop(section);
        Ok((def, commit_ts))
    }

    /// Creates a bitmap index on one column (auto-commit DDL, ADR 0008/0012).
    pub fn create_index(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
        let (def, version, default) = {
            let store = self.store_read();
            let latest = store.catalog.latest_catalog_version();
            let table_def = store.catalog.table_def(latest, table)?;
            let id = IndexId::new(u32::try_from(store.catalog.indexes.len()).map_err(|_| {
                Error::InvalidSchema {
                    message: "too many indexes".to_owned(),
                }
            })?);
            let def = IndexDef {
                id,
                name: name.to_owned(),
                table,
                column,
            };
            def.validate(table_def)?;
            if store.catalog.indexes.iter().any(|e| e.def.name == def.name) {
                return Err(Error::TableExists { name: def.name });
            }
            let default = table_def.default_of(column).clone();
            (def, latest.next(), default)
        };
        let commit_ts = section.durable.meta().visible_ts.next();
        let record = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateIndex(def.clone()),
        });
        match section.durable.commit(&record) {
            Ok(()) => {}
            Err(Error::CommitOutcomeUnknown) => {
                self.poisoned.store(true, Ordering::Release);
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated create_index: {e}"),
        }
        section.push_history(&record);
        let id = def.id;
        let shared = index::IndexShared::new(def.clone(), default);
        let _poison = synchronous::PoisonOnUnwind(&self.poisoned);
        apply_ddl_and_publish(
            &self.locks,
            &self.store,
            &self.visible_ts,
            commit_ts,
            |store| {
                store.catalog.add_index(IndexEntry {
                    commit_ts,
                    version,
                    def,
                })
            },
            || {
                // Inserted before publication, so a snapshot that sees the index finds it.
                write(&self.indexes).insert(id, Arc::new(shared));
                section.sync.advance(commit_ts);
                section.publish(&record);
            },
        );
        drop(section);
        self.add_rep(RepId::Index(id));
        self.spawn_task(RepId::Index(id));
        Ok((id, commit_ts))
    }

    /// Publishes the conflict horizon (commits prune the recent-change table up to it) and
    /// reclaims versions below the version horizon (ADR 0017).
    pub fn gc(&self) -> GcStats {
        // Serialized: concurrent callers wait (Phase 10 spec, "GC, retention budget").
        let _rank = locks::ranked(locks::rank::GC);
        let _gc = self
            .gc
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = self.config.pin_policy;
        // 1. Compaction builds whose pins are older than the guarantee are cancelled
        // (asynchronously: they drop their pins at their next chunk boundary).
        let now = self.clock().now();
        self.cancel_compactions(|age, _| age > policy.read_only_guarantee);
        let mut horizons = self.horizons(); // excludes expired read-write pins
        // 2. The budget loop (ADR 0017): revoke old read-only horizon holders while over.
        let mut over_budget = false;
        loop {
            let retained = self.retained_bytes(horizons);
            if retained <= policy.retention_budget.bytes(self.live_bytes()) {
                break;
            }
            match self.registry.revoke_horizon_holder(
                &self.visible_ts,
                now,
                policy.read_only_guarantee,
            ) {
                Revocation::Revoked { .. } => {}
                Revocation::HolderProtected
                    if self.cancel_compactions(|_, ts| ts == horizons.version) > 0 =>
                {
                    // Asynchronous (Phase 11, ADR 0016 amendment 9): the build drops its pin
                    // at its next chunk boundary and the horizon advances on the next pass;
                    // GC does not wait for it under the GC mutex.
                    break;
                }
                Revocation::HolderProtected => {
                    over_budget = true;
                    self.retention
                        .over_budget_passes
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                Revocation::NothingPinned => break,
            }
            horizons = self.horizons();
        }
        self.retention
            .over_budget
            .store(over_budget, std::sync::atomic::Ordering::Relaxed);
        // 3. Publish the conflict horizon; commits prune the recent-change table up to it.
        self.conflict_horizon.fetch_max(
            horizons.conflict.get(),
            std::sync::atomic::Ordering::Release,
        );
        let horizon = horizons.version;
        let mut stats = GcStats {
            horizon,
            ..GcStats::default()
        };
        // 4. Prune at the version horizon. Incremental: each step is one authority hold of at
        // most `work_batch` change-list entries (ADR 0019).
        for authority in self.authorities() {
            loop {
                let step = authority.prune(horizon, self.work_batch());
                stats.versions_removed += step.stats.versions_removed;
                stats.rows_removed += step.stats.rows_removed;
                if !step.more {
                    break;
                }
            }
        }
        self.version_horizon
            .fetch_max(horizon.get(), std::sync::atomic::Ordering::Release);
        self.prune_projections(horizon);
        self.prune_indexes(horizon);
        stats
    }

    /// Retained bytes of every authority between `horizons` (ADR 0017).
    fn retained_bytes(&self, horizons: Horizons) -> u64 {
        self.authorities()
            .iter()
            .map(|a| a.retained_bytes(horizons.version, horizons.conflict))
            .sum()
    }

    /// Live data size of every authority.
    fn live_bytes(&self) -> u64 {
        self.authorities().iter().map(|a| a.live_bytes()).sum()
    }

    /// Retention metrics now (ADR 0017).
    pub fn retention(&self) -> RetentionStats {
        let horizons = self.registry.current_horizons(&self.visible_ts);
        let live_bytes = self.live_bytes();
        let (expirations, revocations) = self.registry.exclusions();
        let relaxed = std::sync::atomic::Ordering::Relaxed;
        RetentionStats {
            horizons,
            ages: self.pin_ages(),
            retained_bytes: self.retained_bytes(horizons),
            live_bytes,
            budget: self.config.pin_policy.retention_budget.bytes(live_bytes),
            over_budget: self.retention.over_budget.load(relaxed),
            revocations,
            over_budget_passes: self.retention.over_budget_passes.load(relaxed),
            expirations,
            cancelled_compactions: self.retention.cancelled_compactions.load(relaxed),
        }
    }

    /// Writes a checkpoint of the committed state (Phase 13a spec, "Engine checkpoint",
    /// amending Phase 10's protocol): under the checkpoint-run mutex, the commit section is
    /// held only to capture the header, the catalog history, a maintenance pin at `C =
    /// visible_ts` and one O(1) ticket per table; then the system file and the files of every
    /// **dirty** table are written outside every engine lock (rows read from the pin in chunks
    /// of at most `work_batch` per authority hold; ids from short holds of the manifest mutex);
    /// the install, under the manifest mutex, applies each table's edit to its current entry
    /// (clean tables are carried forward: their files kept, `replay_from` raised to `C`, except
    /// LSM tables whose small active memtable the checkpoint keeps in the WAL, Phase 13b work
    /// item 9: their entry is unchanged, so a reopen replays their memtable — at most about
    /// `1.5 × LsmConfig::checkpoint_wal_bytes` of WAL with the checkpoint task, plus a
    /// segment, the frames appended during a checkpoint and those in flight when the WAL
    /// position is read, and at most `max_memtable_age` of commits; [`Self::checkpoint_flushing`]
    /// flushes every memtable). Every projection and index of the catalog at `C` gets its
    /// derived entry by the Phase 14 decision table ("Checkpoint decisions"): an attached one
    /// is written at `C` from its root, raised to `C` (its table unchanged since the entry) or
    /// kept (changed, holding back less than `max(checkpoint_wal_bytes / 2, F)` of WAL); one
    /// not attached at the capture becomes `rebuild-required` and releases the WAL it held
    /// (Phase 14 invariant P2). A no-op when the current manifest is at `C`, no table is dirty
    /// and no derived entry would change. An error leaves the engine usable and the previous
    /// manifest in force (ADR 0012); the files the attempt created are retired.
    pub fn checkpoint(&self) -> Result<()> {
        self.checkpoint_run_with(false)
    }

    /// [`Self::checkpoint`]; `flushing` forces a write of every changed attached
    /// representation ([`Self::checkpoint_flushing`]).
    fn checkpoint_run_with(&self, flushing: bool) -> Result<()> {
        let _rank = locks::ranked(locks::rank::CHECKPOINT_RUN);
        let _run = self
            .checkpoint_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.checkpoint_holding_run(if flushing {
            CheckpointKind::Flushing
        } else {
            CheckpointKind::Plain
        })
    }

    /// [`Self::checkpoint`] that first freezes the active memtable of every LSM table (one
    /// maintenance-priority commit-section step each), so the checkpoint flushes them all, and
    /// that writes every changed attached projection and index (Phase 14 decision table): without
    /// concurrent commits every component's `replay_from` reaches the checkpoint (a
    /// representation not attached at the capture becomes `rebuild-required`, which holds no
    /// WAL) and a reopen right after it replays nothing from the WAL. Commits that land between a
    /// table's freeze and the checkpoint's capture go to a new active memtable, which the
    /// checkpoint may keep in the WAL like a plain one (rule A; code review of item 9, L1), so
    /// under concurrent commits it bounds the replay as a plain checkpoint does, from the
    /// freeze on. A plain checkpoint keeps small memtables in the WAL
    /// (Phase 13b work item 9; a reopen then replays at most about `1.5 ×
    /// LsmConfig::checkpoint_wal_bytes` of WAL for them, plus at most `max_memtable_age` of
    /// commits).
    ///
    /// # Errors
    ///
    /// `Poisoned` if the engine is poisoned; the checkpoint's errors.
    pub fn checkpoint_flushing(&self) -> Result<()> {
        let tables: Vec<_> = self
            .lsm_tables
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for lsm in tables {
            let Some(_section) = self.maintenance_section() else {
                return Err(Error::Poisoned);
            };
            lsm.freeze();
        }
        self.checkpoint_run_with(true)
    }

    /// A stalled helper's checkpoint (ADR 0014 amendment 12): runs only if the checkpoint-run
    /// mutex is free and `still_needed` holds under it; `None` when skipped. A held mutex
    /// means a checkpoint is running (it, or the next one, names the runs; the helper waits on
    /// storage progress instead), possibly on this very thread (a checkpoint hook's commit),
    /// so the helper never waits for it (agent code review of item 7).
    pub(crate) fn try_checkpoint(&self, still_needed: impl FnOnce() -> bool) -> Option<Result<()>> {
        let run = match self.checkpoint_run.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        // Ranked once held: a thread holding the mutex already never gets here.
        let rank = locks::ranked(locks::rank::CHECKPOINT_RUN);
        let result = still_needed().then(|| self.checkpoint_holding_run(CheckpointKind::Help));
        drop(run);
        drop(rank);
        result
    }

    /// [`Self::checkpoint`] with the checkpoint-run mutex held.
    fn checkpoint_holding_run(&self, kind: CheckpointKind) -> Result<()> {
        let capture = self.capture_checkpoint(kind)?;
        {
            let (manifest, _rank) = lock_manifest(&self.manifest);
            let current = manifest.current();
            // P0 rule, extended by 13a step 3 and Phase 14 ("No-op rule"): a checkpoint at an
            // unchanged state is a no-op; a representation that attached since the manifest
            // is written even without commits.
            if current.checkpoint_ts == capture.header.visible_ts
                && current.system.file.is_some()
                && capture.tables.iter().all(|t| !t.ticket.dirty)
                && capture
                    .reps
                    .iter()
                    .all(|r| derived_unchanged(r, current, capture.header.visible_ts))
            {
                return Ok(());
            }
        }
        let hook = self
            .checkpoint_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let before_read = hook.map(|hook| move || hook(self));
        let before_read: Option<&dyn Fn()> = before_read.as_ref().map(|f| f as &dyn Fn());
        let result = write_and_install(&self.manifest, &self.vfs, &capture, before_read);
        drop(capture); // the pin
        result
    }

    /// Checkpoint step 2 (commit section, O(tables + representations + catalog), no I/O and no
    /// row work): the header, the catalog history, the pin, one ticket per table and one
    /// decision per projection and index of the header (Phase 14 spec, "Checkpoint
    /// decisions": the attached writers are the ones in `section.sync`; per representation one
    /// root clone, one epoch load and the `RepPersist` and last-mutation loads).
    fn capture_checkpoint(&self, kind: CheckpointKind) -> Result<CheckpointCapture> {
        let flushing = kind == CheckpointKind::Flushing;
        let probe = self.capture_probe.get(); // its mutex is never taken under the section
        let Some(mut section) = self.commit_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Checkpoint);
        if self.poisoned.load(Ordering::Acquire) || section.durable.poisoned() {
            return Err(Error::Poisoned);
        }
        if let Some(probe) = &probe {
            probe(true);
        }
        let header = section.durable.meta().clone();
        let wal_now = self.wal_appended.load(std::sync::atomic::Ordering::Relaxed);
        self.checkpoint_wal_mark
            .store(wal_now, std::sync::atomic::Ordering::Relaxed);
        let history = section.history.clone();
        debug_assert_eq!(
            history.version_at(header.visible_ts),
            header.catalog_version,
            "the history follows the catalog"
        );
        let pin = SnapshotRegistry::pin_current(
            &self.registry,
            &self.visible_ts,
            PinKind::Maintenance(MaintenancePurpose::Checkpoint),
            &*self.config.clock,
        );
        debug_assert_eq!(pin.ts(), header.visible_ts, "published under the section");
        let store = self.store_read();
        let tables = header
            .tables
            .iter()
            .map(|(&id, meta)| {
                let authority = store.authority(id).clone();
                let ticket = authority.begin_checkpoint(header.visible_ts, meta.next_sequence);
                CapturedTable {
                    id,
                    authority,
                    ticket,
                }
            })
            .collect::<Vec<_>>();
        let reps = header
            .projections
            .iter()
            .map(|(&p, (def, _))| (RepId::Projection(p), def.table))
            .chain(
                header
                    .indexes
                    .iter()
                    .map(|(&i, (def, _))| (RepId::Index(i), def.table)),
            )
            .map(|(rep, table)| {
                let key = persist::rep_key(rep);
                // Decide first; only a `Write` takes the root (code review of item 5a, L2).
                let attached = section.sync.get(rep).filter(|w| w.persists()).map(|w| {
                    let control = w.control();
                    (w, control.epoch(), control.persist.clone())
                });
                let Some((writer, epoch, handle)) = attached else {
                    // Not attached (also a representation without state yet): its handle is
                    // looked up after the section.
                    return CapturedRep {
                        key,
                        decision: RepCapture::RebuildRequired,
                        epoch: 0,
                        persisted: persist::PersistState::default(),
                        persist: None,
                    };
                };
                let persisted = handle.load();
                let inputs = persist::Inputs {
                    epoch,
                    persisted,
                    last_mut: store.last_mutation(table),
                    flushing,
                    wal_now,
                    checkpoint_wal_bytes: self.config.lsm.checkpoint_wal_bytes,
                    help: kind == CheckpointKind::Help,
                };
                let decision = match persist::decide_capture(&inputs) {
                    persist::Decided::Write => RepCapture::Write(
                        writer
                            .persist_root()
                            .expect("a writer that persists has a root"),
                    ),
                    persist::Decided::Raise => RepCapture::Raise,
                    persist::Decided::Keep => RepCapture::Keep,
                    persist::Decided::RebuildRequired => RepCapture::RebuildRequired,
                };
                CapturedRep {
                    key,
                    decision,
                    epoch,
                    persisted,
                    persist: Some(handle),
                }
            })
            .collect::<Vec<_>>();
        self.capture_steps.store(
            u64::try_from(tables.len() + reps.len()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        drop(store);
        if let Some(probe) = &probe {
            probe(false);
        }
        drop(section);
        let mut reps = reps;
        for r in reps.iter_mut().filter(|r| r.persist.is_none()) {
            r.persist = self.rep_persist(r.key);
        }
        Ok(CheckpointCapture::pinned(
            header,
            history,
            pin,
            tables,
            reps,
            wal_now,
            self.config.block_rows,
        ))
    }

    /// A representation's [`persist::RepPersist`] (the map locks are leaves; taken after the
    /// commit section).
    fn rep_persist(&self, key: RepKey) -> Option<std::sync::Arc<persist::RepPersist>> {
        match key {
            RepKey::Projection(p) => self
                .projection_state(p)
                .map(|s| s.rep.control().persist.clone()),
            RepKey::Index(i) => self.index_state(i).map(|s| s.rep.control().persist.clone()),
        }
    }

    /// **Test only:** the table's last-mutation timestamp (Phase 14: the checkpoint capture's
    /// `last_mut`; after recovery the last replayed commit that mutated it, code review of item
    /// 5a, M1).
    #[doc(hidden)]
    pub fn table_last_mutation(&self, table: TableId) -> Timestamp {
        self.store_read().last_mutation(table)
    }

    /// **Test only:** the steps of the last checkpoint capture in the commit section, one per
    /// table and one per projection and index (Phase 14 exit criterion 8: O(tables +
    /// representations), no row work).
    #[doc(hidden)]
    pub fn checkpoint_capture_steps(&self) -> u64 {
        self.capture_steps
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Heap of every attached projection and index (Phase 14 spec, "Out": representations are
    /// resident, reported here and not part of `LsmConfig::memory_budget`): per projection its
    /// published segment and delta log ([`nexdb_column::Segment::heap_bytes`],
    /// [`nexdb_column::DeltaRoot::heap_bytes`]), per index its published root and the writer's
    /// tables as of its last publication. Estimates from slot sizes and lengths. Loads each
    /// published root (a root-cell hold of an `Arc` clone each) and reads it with no lock:
    /// O(representations + segment blocks + index values and chunks), no row work. Not
    /// counted: a representation that is not attached (its build), a swap's follower
    /// generation, and old generations readers still hold.
    pub fn representation_bytes(&self) -> RepresentationBytes {
        let mut out = RepresentationBytes::default();
        for p in self.projection_states() {
            if let root::Root::Live(r) = &*p.rep.root.load(&self.locks) {
                out.segments += r.delta.segment.heap_bytes();
                out.deltas += r.delta.heap_bytes();
            }
        }
        for i in self.index_states() {
            if let root::Root::Live(r) = &*i.rep.root.load(&self.locks) {
                let tables = i.tables_bytes.load(std::sync::atomic::Ordering::Relaxed);
                out.indexes += r.heap_bytes() + usize::try_from(tables).unwrap_or(usize::MAX);
            }
        }
        out
    }

    /// **Test only:** sets a probe that the checkpoint capture calls with `true` right after
    /// it entered the commit section and with `false` right before it leaves it (Phase 14
    /// exit criterion 8: `tests/capture_bound.rs` counts the capture's allocations with it).
    /// The probe runs under the commit section: it must not take engine locks.
    #[doc(hidden)]
    pub fn set_capture_probe(&self, probe: Option<CaptureProbe>) {
        self.capture_probe.set(probe);
    }

    /// What the checkpointer wrote and deleted since open (bytes per file kind, installs,
    /// `max_buffered`; Phase 13a exit criteria 2 and 9). Takes the manifest mutex.
    pub fn checkpoint_stats(&self) -> CheckpointStats {
        *lock_manifest(&self.manifest).0.stats()
    }

    /// **Test only:** the current manifest (the last one installed or chosen at recovery).
    /// Takes the manifest mutex.
    #[doc(hidden)]
    pub fn current_manifest(&self) -> ManifestV2 {
        lock_manifest(&self.manifest).0.current().clone()
    }

    /// Under the commit section (O(catalog), no rows): the durable meta state as a checkpoint
    /// header, a maintenance pin at its `visible_ts`, and with `subscribe` a commit-stream
    /// subscription of unbounded capacity whose first record is `visible_ts + 1`.
    pub(crate) fn capture_header(
        &self,
        purpose: MaintenancePurpose,
        subscribe: bool,
    ) -> Result<(
        DurableMeta,
        SnapshotPin,
        Option<std::sync::Arc<Subscription>>,
    )> {
        let Some(mut section) = self.commit_section() else {
            return Err(Error::Poisoned);
        };
        if self.poisoned.load(Ordering::Acquire) || section.durable.poisoned() {
            return Err(Error::Poisoned);
        }
        let header = section.durable.meta().clone();
        let pin = SnapshotRegistry::pin_current(
            &self.registry,
            &self.visible_ts,
            PinKind::Maintenance(purpose),
            &*self.config.clock,
        );
        debug_assert_eq!(pin.ts(), header.visible_ts, "published under the section");
        let subscription = subscribe.then(|| {
            let sub = std::sync::Arc::new(Subscription::with_locks(usize::MAX, self.locks.clone()));
            section.subscriptions.push(sub.clone());
            sub
        });
        Ok((header, pin, subscription))
    }

    /// **Test only:** sets a hook that runs before every checkpoint chunk read, with the
    /// checkpoint mutex held and no other engine lock (Phase 10 spec, checkpoint interleaving
    /// tests: the hook may commit).
    #[doc(hidden)]
    pub fn set_checkpoint_hook(&self, hook: Option<CheckpointHook>) {
        *self
            .checkpoint_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Number of keys in a table's key index (tests and measurements).
    pub fn key_index_len(&self, table: TableId) -> usize {
        self.authority(table).map_or(0, |a| a.key_count())
    }

    /// The latest committed version of every live row with its commit timestamp, at
    /// `visible_ts`, read in chunks from a read-only pin (tests and measurements).
    ///
    /// # Errors
    ///
    /// An authority read error (Phase 13b).
    pub fn latest_versions(
        &self,
        table: TableId,
    ) -> Result<Vec<(nexdb_core::RowId, Timestamp, nexdb_core::Row)>> {
        let Some(authority) = self.authority(table) else {
            return Ok(Vec::new());
        };
        // A read-only pin keeps the snapshot readable between chunks: an unpinned chunked scan
        // could lose versions to a commit and a GC step in between (review finding 3).
        let pin = SnapshotRegistry::pin_current(
            &self.registry,
            &self.visible_ts,
            PinKind::ReadOnly,
            &*self.config.clock,
        );
        let mut rows = Vec::new();
        let mut after = None;
        loop {
            let chunk = authority.scan_chunk(pin.ts(), after, self.work_batch())?;
            rows.extend(chunk.rows);
            match chunk.resume_after {
                Some(id) => after = Some(id),
                None => return Ok(rows),
            }
        }
    }

    /// Number of versions held for a table (tests and measurements).
    pub fn version_count(&self, table: TableId) -> usize {
        self.authority(table).map_or(0, |a| a.version_count())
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

/// Streams a full-state component's rows into an authority (`load_row` returns `false` for a
/// duplicate `RowId` or primary key): from its `.tbl` file, whose body CRC is checked before the
/// last row is returned, or from the P0 checkpoint's rows of an upgraded table.
fn load_component_rows(
    entry: &FullStateEntry,
    def: &TableDef,
    created_at: Timestamp,
    legacy: Option<std::collections::BTreeMap<nexdb_core::RowId, (Timestamp, nexdb_core::Row)>>,
    vfs: &dyn Vfs,
    names: &[String],
    load_row: &dyn Fn(nexdb_core::RowId, Timestamp, nexdb_core::Row) -> bool,
) -> Result<()> {
    let duplicate = |file: &str, id: nexdb_core::RowId| {
        corrupted(
            file,
            format!("table {}: duplicate row or primary key at {id:?}", def.id),
        )
    };
    match (entry.file, legacy) {
        (Some(_), _) => {
            let mut reader = TableFileReader::open(vfs, names, entry, def, created_at)?;
            while let Some((id, ts, row)) = reader.next_row()? {
                if !load_row(id, ts, row) {
                    return Err(duplicate(reader.name(), id));
                }
            }
            Ok(())
        }
        (None, Some(rows)) => {
            for (id, (ts, row)) in rows {
                if !load_row(id, ts, row) {
                    return Err(duplicate("P0 checkpoint", id));
                }
            }
            Ok(())
        }
        (None, None) => Err(corrupted(
            "manifest",
            format!("table {}: full-state entry without a file", def.id),
        )),
    }
}

/// The heap of the attached projections and indexes ([`EngineInner::representation_bytes`],
/// estimates; Phase 14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepresentationBytes {
    /// The projections' published segments.
    pub segments: usize,
    /// The projections' published delta logs (chunks, arenas, runs, row sets).
    pub deltas: usize,
    /// The indexes' published roots (bitmaps, D) and their writers' tables (latest values,
    /// interned values, D maps).
    pub indexes: usize,
}

impl RepresentationBytes {
    /// The sum of every part.
    pub fn total(&self) -> usize {
        self.segments + self.deltas + self.indexes
    }
}

/// A test probe of the checkpoint capture ([`EngineInner::set_capture_probe`]).
pub type CaptureProbe = std::sync::Arc<dyn Fn(bool) + Send + Sync>;

/// The capture probe's cell: a leaf mutex read once per capture, before the commit section.
#[derive(Default)]
struct CaptureProbeCell(std::sync::Mutex<Option<CaptureProbe>>);

impl CaptureProbeCell {
    fn get(&self) -> Option<CaptureProbe> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set(&self, probe: Option<CaptureProbe>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = probe;
    }
}

/// A test hook run before every checkpoint chunk read ([`EngineInner::set_checkpoint_hook`]).
pub type CheckpointHook = std::sync::Arc<dyn Fn(&EngineInner) + Send + Sync>;

/// Checkpoint steps 4–6 (the runtime checkpoint and recovery's re-persist): write the system
/// file, the dirty tables' files and the files of the representations decided `Write`, sync
/// the directory, install the next manifest (derived entries by the decisions, Phase 14), then
/// (manifest mutex still held) `installed` for every table, each representation's
/// `RepPersist` set to describe its installed entry, retire the replaced files and clean up.
/// On an error the files this attempt created are retired, the previous manifest stays in
/// force and no `RepPersist` changes.
pub(crate) fn write_and_install(
    manifest: &std::sync::Mutex<Checkpointer>,
    vfs: &std::sync::Arc<dyn Vfs>,
    capture: &CheckpointCapture,
    before_read: Option<&dyn Fn()>,
) -> Result<()> {
    let queue = lock_manifest(manifest).0.retire_queue();
    let mut attempt = Attempt {
        queue,
        files: ComponentFiles::new(manifest, vfs.as_ref(), before_read),
        installed: false,
    };
    install_capture(
        manifest,
        vfs,
        capture,
        &mut attempt.files,
        &mut attempt.installed,
    )
    // `attempt` drops here: unless the manifest was installed, its files are retired (an
    // error, or a panic unwinding through a write; code review of item 5b, L1).
}

/// The files of one checkpoint attempt, retired when it ends without an installed manifest
/// (an error or a panic mid-write), so they do not stay on disk as orphans until the next
/// recovery's scan (code review of item 5b, L1).
struct Attempt<'a> {
    queue: nexdb_log::checkpoint::RetireQueue,
    files: ComponentFiles<'a>,
    /// Set right after `Checkpointer::install` succeeded: the files are referenced.
    installed: bool,
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.installed {
            self.queue.retire_all(self.files.created().iter().copied());
        }
    }
}

/// [`write_and_install`] without the retirement on error; sets `installed` once the manifest
/// is installed.
fn install_capture(
    manifest_mutex: &std::sync::Mutex<Checkpointer>,
    vfs: &std::sync::Arc<dyn Vfs>,
    capture: &CheckpointCapture,
    files: &mut ComponentFiles<'_>,
    installed: &mut bool,
) -> Result<()> {
    let c = capture.header.visible_ts;
    // Rows are read at the checkpoint pin (`= C`); recovery's re-persist has no pin: no
    // commit or GC runs before the engine starts.
    let pin_ts = capture.pin_ts();
    debug_assert_eq!(pin_ts, c, "the pin is at the checkpoint timestamp");
    let id = files.allocate()?;
    let system = write_system_file(
        files.vfs(),
        id,
        c,
        capture.header.next_txn_id,
        &capture.history,
    )?;
    let mut edits = std::collections::BTreeMap::new();
    for t in capture.tables.iter().filter(|t| t.ticket.dirty) {
        edits.insert(
            t.id,
            t.authority.write_checkpoint(&t.ticket, pin_ts, files)?,
        );
    }
    // Phase 14 "Write": outside every engine lock but the manifest mutex's short `allocate`
    // holds; the captured root keeps its generation alive until the write ends.
    // The test hook runs before each representation write too, so commits, swaps and prunes
    // interleave with it (the content-equality tests).
    let mut written = std::collections::BTreeMap::new();
    for r in &capture.reps {
        if let RepCapture::Write(root) = &r.decision {
            let id = files.allocate()?;
            files.before_read();
            let (file, buffered) = persist::write_rep_file(
                files.vfs(),
                id,
                r.key,
                &capture.header,
                capture.block_rows,
                root,
            )?;
            files.note_buffered(buffered);
            written.insert(r.key, file);
        }
    }
    vfs.sync_dir()?;

    let (mut manifest, _rank) = lock_manifest(manifest_mutex);
    manifest.note_buffered(files.max_buffered());
    let previous = manifest.current().clone();
    let name = manifest_name(previous.n + 1);
    let created: std::collections::BTreeSet<_> = files.created().iter().copied().collect();
    let mut next = ManifestV2 {
        n: 0,
        checkpoint_ts: c,
        next_file_id: previous.next_file_id,
        system: SystemEntry {
            replay_from: c,
            file: Some(system),
        },
        tables: std::collections::BTreeMap::new(),
        derived: std::collections::BTreeMap::new(),
    };
    // The derived map from the decisions, applied to the entries current at install time
    // (only checkpoints write derived entries, and they are serialized).
    for r in &capture.reps {
        let state = match derived_entry(r, c, &previous, &written) {
            Ok(state) => state,
            Err(reason) => {
                // An engine bug (only serialized checkpoints write derived entries and
                // `RepPersist`). Failing the checkpoint would make every later one fail the
                // same way and the WAL grow without bound (code review of item 5a, L4), so
                // release builds install kind 4 instead: it names no file and holds no WAL,
                // and `RepPersist` is cleared below, so the next attached capture writes.
                manifest.note_derived_mismatch(); // counted (code review of item 5b, L2)
                debug_assert!(false, "{:?}: {reason}", r.key);
                DerivedState::RebuildRequired
            }
        };
        check_derived_file(&name, r.key, state, &previous, &created)?;
        next.derived.insert(r.key, state);
    }
    for t in &capture.tables {
        // Carried forward: for a full-state table no mutation was committed in
        // `(replay_from, C]` and `next_sequence` moves only with committed mutations, so its
        // file is its state; for an LSM table every commit `≤ C` is in its runs. A ticket that
        // keeps the WAL (an LSM table whose active memtable was not frozen at `C`,
        // Phase 13b work item 9) is carried forward unchanged: the WAL after its
        // `replay_from` still holds that memtable.
        let edit = edits.remove(&t.id).unwrap_or(if t.ticket.keeps_wal {
            ComponentEdit::RaiseReplayFrom {
                ts: Timestamp::ZERO,
                next_sequence: 0,
            }
        } else {
            ComponentEdit::RaiseReplayFrom {
                ts: c,
                next_sequence: t.ticket.next_sequence,
            }
        });
        let entry = edit
            .apply(t.id, previous.tables.get(&t.id))
            .map_err(|reason| corrupted(&name, format!("table {}: {reason}", t.id)))?;
        check_full_state_file(&name, t.id, &entry, &previous, &created)?;
        next.tables.insert(t.id, entry);
    }
    manifest.install(next)?;
    *installed = true;
    for t in &capture.tables {
        t.authority.installed(&manifest.current().tables[&t.id]);
    }
    // Phase 14: `RepPersist` describes the installed entry (still under the manifest mutex).
    // A representation rebuilt between the capture and here gets the capture's (old) epoch,
    // so its next capture writes instead of raising.
    let wal_now = capture.wal_now;
    for r in &capture.reps {
        let Some(handle) = &r.persist else {
            continue; // recovery's re-persist: the engine start initializes it
        };
        let installed = manifest.current().derived.get(&r.key).copied();
        match (&r.decision, installed) {
            (RepCapture::Write(_), Some(DerivedState::Persisted(e))) => {
                handle.set(persist::PersistState {
                    replay_from: c,
                    file_bytes: e.file.len,
                    replay_wal: wal_now,
                    epoch: r.epoch,
                });
            }
            (RepCapture::Raise, Some(DerivedState::Persisted(_))) => {
                handle.set(persist::PersistState {
                    replay_from: c,
                    replay_wal: wal_now,
                    epoch: r.epoch,
                    ..r.persisted
                });
            }
            (RepCapture::Keep, Some(DerivedState::Persisted(_))) => {}
            // `RebuildRequired`, or the fallback above.
            _ => handle.clear(),
        }
    }
    manifest.retire_replaced(&previous);
    manifest.cleanup();
    Ok(())
}

/// The derived entry a decision installs (Phase 14 decision table), relative to the current
/// manifest's entry: `Write` at `c` with the file this checkpoint wrote; `Raise` to `c` with the
/// current entry's file; `Keep` the current entry; `RebuildRequired` kind 4. `Raise` and
/// `Keep` need the current entry to be the persisted one the capture read; an `Err` (that
/// mismatch, or a `Write` without its file) is an engine bug, which the install turns into
/// kind 4 (code review of item 5a, L4).
fn derived_entry(
    r: &CapturedRep,
    c: Timestamp,
    current: &ManifestV2,
    written: &std::collections::BTreeMap<RepKey, nexdb_log::files::FileRef>,
) -> std::result::Result<DerivedState, String> {
    let entry = || match current.derived.get(&r.key) {
        Some(DerivedState::Persisted(e)) if e.replay_from == r.persisted.replay_from => Ok(*e),
        other => Err(format!(
            "the capture read an entry at {} but the current manifest has {other:?}",
            r.persisted.replay_from
        )),
    };
    Ok(match &r.decision {
        RepCapture::Write(_) => DerivedState::Persisted(nexdb_log::manifest::DerivedEntry {
            replay_from: c,
            file: *written.get(&r.key).ok_or("written file missing")?,
        }),
        RepCapture::Raise => DerivedState::Persisted(nexdb_log::manifest::DerivedEntry {
            replay_from: c,
            ..entry()?
        }),
        RepCapture::Keep => DerivedState::Persisted(entry()?),
        RepCapture::RebuildRequired => DerivedState::RebuildRequired,
    })
}

/// The no-op rule's per-representation part (Phase 14 spec, "No-op rule"): `Raise` or `Keep`
/// leaving the entry unchanged, or `RebuildRequired` with a kind 4 entry already.
fn derived_unchanged(r: &CapturedRep, current: &ManifestV2, c: Timestamp) -> bool {
    match (&r.decision, current.derived.get(&r.key)) {
        (RepCapture::Keep, Some(DerivedState::Persisted(_))) => true,
        (RepCapture::Raise, Some(DerivedState::Persisted(e))) => e.replay_from == c,
        (RepCapture::RebuildRequired, Some(DerivedState::RebuildRequired)) => true,
        _ => false,
    }
}

/// The install assertion for derived entries (Phase 14 spec, "Install"; release builds too):
/// a kind 5 entry names a file of its kind that the current manifest references or that this
/// checkpoint attempt created (review of item 3, L1: per attempt, not per checkpointer).
fn check_derived_file(
    manifest: &str,
    key: RepKey,
    state: DerivedState,
    current: &ManifestV2,
    created: &std::collections::BTreeSet<nexdb_log::files::FileId>,
) -> Result<()> {
    let DerivedState::Persisted(e) = state else {
        return Ok(());
    };
    let kind = key.file_kind();
    if created.contains(&e.file.id) || current.files().any(|(k, f)| k == kind && f == e.file) {
        Ok(())
    } else {
        Err(corrupted(
            manifest,
            format!(
                "{key:?}: file {} neither in the current manifest as {} nor written by this \
                 checkpoint",
                e.file.id.0,
                kind.ext()
            ),
        ))
    }
}

pub(crate) use capture::CheckpointCapture;

/// The checkpoint capture in its own module so its `pin` is private: only the two
/// constructors set it, and only [`CheckpointCapture::for_recovery`] leaves it empty (13a
/// item 6 review).
mod capture {
    use nexdb_core::Timestamp;
    use nexdb_log::{CatalogHistory, DurableMeta};

    use crate::CapturedTable;
    use crate::persist::CapturedRep;
    use crate::registry::SnapshotPin;

    /// What a checkpoint captured in the commit section (or, for recovery's re-persist, from the
    /// recovered state).
    pub(crate) struct CheckpointCapture {
        pub header: DurableMeta,
        pub history: std::sync::Arc<CatalogHistory>,
        /// The maintenance pin at `header.visible_ts`, dropped with the capture after the install;
        /// `None` only for recovery's re-persist (nothing commits or collects garbage before the
        /// engine starts). Private: set by the constructors only.
        pin: Option<SnapshotPin>,
        /// Every table of `header` with its authority and ticket.
        pub tables: Vec<CapturedTable>,
        /// Every projection and index of `header` with its decision (Phase 14).
        pub reps: Vec<CapturedRep>,
        /// The WAL appended-bytes counter at the capture (`RepPersist::replay_wal`).
        pub wal_now: u64,
        /// The engine's `block_rows` (segment files, rule S6).
        pub block_rows: usize,
    }

    impl CheckpointCapture {
        /// A runtime checkpoint's capture, pinned at `header.visible_ts`.
        pub(crate) fn pinned(
            header: DurableMeta,
            history: std::sync::Arc<CatalogHistory>,
            pin: SnapshotPin,
            tables: Vec<CapturedTable>,
            reps: Vec<CapturedRep>,
            wal_now: u64,
            block_rows: usize,
        ) -> Self {
            debug_assert_eq!(pin.ts(), header.visible_ts, "pinned at the checkpoint");
            Self {
                header,
                history,
                pin: Some(pin),
                tables,
                reps,
                wal_now,
                block_rows,
            }
        }

        /// The timestamp rows are read at: the pin's, or `C` for recovery's pinless capture.
        pub(crate) fn pin_ts(&self) -> Timestamp {
            self.pin
                .as_ref()
                .map_or(self.header.visible_ts, SnapshotPin::ts)
        }

        /// The capture of recovery's re-persist (code review of item 5b): no maintenance pin,
        /// which is sound only because the engine has not started yet (no commit, GC pass or
        /// maintenance task can run against the authorities). Runtime checkpoints capture through
        /// `EngineInner::checkpoint`, which always pins.
        pub(crate) fn for_recovery(
            header: DurableMeta,
            history: std::sync::Arc<CatalogHistory>,
            tables: Vec<CapturedTable>,
            reps: Vec<CapturedRep>,
            block_rows: usize,
        ) -> Self {
            Self {
                header,
                history,
                pin: None,
                tables,
                reps,
                wal_now: 0,
                block_rows,
            }
        }
    }
}

pub(crate) struct CapturedTable {
    pub id: TableId,
    pub authority: std::sync::Arc<dyn Authority>,
    pub ticket: CheckpointTicket,
}

/// The install assertion (review 13a-2, 13a-2.6; release builds too): a full-state entry names
/// a file that the current manifest references or that this checkpoint wrote.
fn check_full_state_file(
    manifest: &str,
    table: TableId,
    entry: &TableComponent,
    current: &ManifestV2,
    created: &std::collections::BTreeSet<nexdb_log::files::FileId>,
) -> Result<()> {
    let TableComponent::FullState(e) = entry else {
        return Ok(());
    };
    match e.file {
        None => Err(corrupted(
            manifest,
            format!("table {table}: full-state entry without a file"),
        )),
        Some(f) if created.contains(&f.id) || current.files().any(|(_, g)| g == f) => Ok(()),
        Some(f) => Err(corrupted(
            manifest,
            format!(
                "table {table}: file {} neither in the current manifest nor written by this \
                 checkpoint",
                f.id.0
            ),
        )),
    }
}

/// A checkpoint's rows: each table's authority read at the checkpoint pin, one chunk of at most
/// `work_batch` row chains per authority hold (ADR 0019).
pub(crate) struct EngineSource<'a> {
    pub engine: &'a EngineInner,
    pub ts: Timestamp,
    pub hook: Option<CheckpointHook>,
}

impl CheckpointSource for EngineSource<'_> {
    fn next_chunk(
        &mut self,
        table: TableId,
        after: Option<nexdb_core::RowId>,
    ) -> Result<nexdb_core::RowChunk> {
        if let Some(hook) = &self.hook {
            hook(self.engine);
        }
        let authority = self
            .engine
            .authority(table)
            .ok_or(Error::UnknownTable { table })?;
        authority.scan_chunk(self.ts, after, self.engine.work_batch())
    }
}

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used, clippy::disallowed_methods)] // ADR 0011: a real thread holds the lock
mod tests {
    use super::*;
    use nexdb_core::{ColumnDef, DataType, Row, Value};

    fn engine_with_table(config: EngineConfig) -> Engine {
        let e = Engine::create(std::sync::Arc::new(nexdb_log::SimVfs::new(1)), config).unwrap();
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: ColumnId::ZERO,
        })
        .unwrap();
        e
    }

    /// Exit criterion 1: writes in a read-only transaction fail before any other check and
    /// buffer nothing; its commit never takes the commit mutex, so it still answers after the
    /// mutex was poisoned.
    #[test]
    fn read_only_transactions_reject_writes_and_skip_the_commit_mutex() {
        let e = engine_with_table(EngineConfig::default());
        let mut tx = e.begin();
        let id = tx
            .insert(TableId::ZERO, Row::new(vec![Value::Int64(1)]))
            .unwrap();
        tx.commit().unwrap();
        let mut ro = e.begin_read_only();
        assert_eq!(ro.kind(), TxnKind::ReadOnly);
        let row = Row::new(vec![Value::Int64(2)]);
        assert_eq!(
            ro.insert(TableId::ZERO, row.clone()),
            Err(Error::ReadOnlyTransaction)
        );
        // Before any other check: an unknown table and a missing row still report this.
        assert_eq!(
            ro.insert(TableId::new(9), row.clone()),
            Err(Error::ReadOnlyTransaction)
        );
        assert_eq!(
            ro.update(TableId::ZERO, id, row.clone()),
            Err(Error::ReadOnlyTransaction)
        );
        assert_eq!(
            ro.delete(TableId::ZERO, id),
            Err(Error::ReadOnlyTransaction)
        );
        assert!(!ro.has_writes(), "nothing buffered");
        let mut at = e.read_at(e.visible_ts()).unwrap();
        assert_eq!(at.kind(), TxnKind::ReadOnly);
        assert_eq!(
            at.delete(TableId::ZERO, id),
            Err(Error::ReadOnlyTransaction)
        );
        assert_eq!(e.begin().kind(), TxnKind::ReadWrite);
        // Poison the commit mutex.
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                let _section = e.commit.lock().unwrap();
                panic!("poison the commit mutex");
            });
            assert!(handle.join().is_err());
        });
        assert!(e.commit.is_poisoned());
        assert_eq!(ro.scan(TableId::ZERO).unwrap().len(), 1);
        assert_eq!(ro.commit(), Ok(None), "no commit mutex taken");
        assert_eq!(e.begin_read_only().commit(), Ok(None));
        let mut rw = e.begin();
        rw.insert(TableId::ZERO, row).unwrap();
        assert_eq!(rw.commit(), Err(Error::Poisoned));
    }

    /// The commit section never reads an authority (Phase 10 spec, exit criterion 5): a read
    /// inside it panics in debug builds.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "the commit section read an authority")]
    fn an_authority_read_in_the_commit_section_panics() {
        let e = engine_with_table(EngineConfig::default());
        let authority = e.authority(TableId::ZERO).unwrap();
        let _section = e.commit_section().unwrap();
        let _ = authority.key_owner(e.visible_ts(), &Value::Int64(1));
    }

    /// The flag is per thread and ends with the guard: reads after the section, and the debug
    /// cross-check inside it, are allowed.
    #[test]
    fn the_commit_section_flag_ends_with_its_guard() {
        let e = engine_with_table(EngineConfig::default());
        let authority = e.authority(TableId::ZERO).unwrap();
        {
            let _section = e.commit_section().unwrap();
            let _check = locks::enter_cross_check();
            assert!(!locks::in_commit_section());
            assert_eq!(
                authority
                    .get(
                        e.visible_ts(),
                        nexdb_core::RowId::new(nexdb_core::PartitionId::ZERO, 0)
                    )
                    .unwrap(),
                None
            );
        }
        assert!(!locks::in_commit_section());
        assert_eq!(
            authority
                .key_owner(e.visible_ts(), &Value::Int64(1))
                .unwrap(),
            None
        );
    }

    /// `wait_until_covered`'s timeout runs on the engine clock (review finding 9): with a
    /// background executor that never steps, it returns `false` once the `SimClock` passes the
    /// deadline.
    #[test]
    fn wait_until_covered_times_out_on_sim_clock() {
        #[derive(Default)]
        struct Never;
        impl Executor for Never {
            fn spawn(&self, _task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle {
                TaskHandle::new(|| ())
            }
            fn shutdown(&self) {}
        }
        let clock = SimClock::new();
        let e = engine_with_table(EngineConfig {
            executor: Some(std::sync::Arc::new(Never)),
            clock: clock.clone(),
            ..EngineConfig::default()
        });
        let (p, _) = e
            .create_projection("p", TableId::ZERO, vec![ColumnId::ZERO])
            .unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                let covered =
                    e.wait_for_coverage(p, e.visible_ts(), std::time::Duration::from_secs(3600));
                done.store(true, Ordering::Release);
                covered
            });
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(
                !done.load(Ordering::Acquire),
                "real time does not time it out"
            );
            clock.advance(std::time::Duration::from_secs(3601));
            assert!(!waiter.join().unwrap(), "timed out");
        });
    }

    fn kv_def() -> TableDef {
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![col("k"), col("v")],
            primary_key: ColumnId::ZERO,
            storage: Default::default(),
            evolution: Default::default(),
        }
    }

    /// Phase 15 (code review of item 2a): a component of the other storage family than the
    /// catalog's (an LSM entry for a reference table, a full-state entry for a column table) is
    /// `CheckpointCorrupted`; a column table opens its LSM entry.
    #[test]
    fn open_authority_rejects_a_component_of_another_storage() {
        use nexdb_log::manifest::{LsmEntry, LsmTree};
        let vfs = nexdb_log::SimVfs::new(1);
        let locks = std::sync::Arc::new(locks::LockStats::new(false));
        let ts = Timestamp::new;
        let config = EngineConfig {
            row_storage: RowStorage::Lsm,
            ..EngineConfig::default()
        };
        let env = lsm::LsmEnv::new(
            std::sync::Arc::new(vfs.clone()),
            nexdb_log::checkpoint::RetireQueue::default(),
            &config.lsm,
        );
        let open = |def: &TableDef, component: &TableComponent| {
            EngineInner::open_authority(
                &config,
                &locks,
                &env,
                def,
                ts(1),
                component,
                None,
                &vfs,
                &[],
            )
            .map(|t| t.authority)
        };
        let lsm_entry = TableComponent::Lsm(LsmEntry {
            table: kv_def().id,
            replay_from: ts(3),
            next_sequence: 0,
            live_bytes: 0,
            rows: LsmTree::default(),
            keys: LsmTree::default(),
        });
        let full = TableComponent::FullState(nexdb_log::manifest::FullStateEntry {
            table: kv_def().id,
            replay_from: ts(3),
            next_sequence: 0,
            file: None,
        });
        let reference = TableDef {
            storage: nexdb_core::TableStorage::Reference,
            ..kv_def()
        };
        let column = TableDef {
            storage: nexdb_core::TableStorage::Column,
            ..kv_def()
        };
        for (def, component) in [(&reference, &lsm_entry), (&column, &full)] {
            assert!(
                matches!(open(def, component), Err(Error::CheckpointCorrupted { .. })),
                "{:?} with {component:?}",
                def.storage
            );
        }
        assert!(
            open(&column, &lsm_entry).is_ok(),
            "a column table opens its LSM entry"
        );
    }

    /// Phase 13a item 5b: `open_authority` refuses an LSM component (13b) with `Unsupported`
    /// naming the table, and a full-state file whose rows repeat a primary key (the reader
    /// leaves uniqueness to the loading authority) with `CheckpointCorrupted`, for both
    /// authority kinds; a valid file loads with coverage `[replay_from, replay_from]`, the
    /// entry as its component and the entry's `next_sequence`.
    #[test]
    fn open_authority_checks_the_component() {
        use nexdb_core::{PartitionId, RowChunk, RowId};
        use nexdb_log::components::{TableFileHeader, TableFileWriter};
        use nexdb_log::files::FileId;
        use nexdb_log::manifest::{LsmEntry, LsmTree};
        let vfs = nexdb_log::SimVfs::new(1);
        let locks = std::sync::Arc::new(locks::LockStats::new(false));
        let def = kv_def();
        let ts = Timestamp::new;
        let lsm = TableComponent::Lsm(LsmEntry {
            table: def.id,
            replay_from: ts(3),
            next_sequence: 0,
            live_bytes: 0,
            rows: LsmTree::default(),
            keys: LsmTree::default(),
        });
        let config = EngineConfig {
            row_storage: RowStorage::Reference,
            ..EngineConfig::default()
        };
        let open = |c: &EngineConfig, component: &TableComponent| {
            let names = vfs.list().unwrap();
            let env = lsm::LsmEnv::new(
                std::sync::Arc::new(vfs.clone()),
                nexdb_log::checkpoint::RetireQueue::default(),
                &c.lsm,
            );
            EngineInner::open_authority(c, &locks, &env, &def, ts(1), component, None, &vfs, &names)
                .map(|t| t.authority)
        };
        assert!(matches!(
            open(&config, &lsm),
            Err(Error::Unsupported { message }) if message.contains("table t is stored as an LSM tree")
        ));
        let row = |k: i64| Row::new(vec![Value::Int64(k), Value::Int64(0)]);
        let rid = |s: u64| RowId::new(PartitionId::ZERO, s);
        let write = |id: u64, keys: &[i64]| {
            let header = TableFileHeader {
                table: def.id,
                created_at: ts(1),
                written_at: ts(3),
                next_sequence: 10,
            };
            let mut w = TableFileWriter::new(&vfs, FileId(id), header).unwrap();
            let rows = keys
                .iter()
                .enumerate()
                .map(|(i, k)| (rid(i as u64), ts(2), row(*k)))
                .collect();
            w.push_chunk(&RowChunk {
                rows,
                resume_after: None,
            })
            .unwrap();
            let file = w.finish().unwrap();
            vfs.sync_dir().unwrap();
            TableComponent::FullState(FullStateEntry {
                table: def.id,
                replay_from: ts(3),
                next_sequence: 10,
                file: Some(file),
            })
        };
        let duplicate = write(5, &[7, 7]);
        let valid = write(6, &[7, 8]);
        let columnar = EngineConfig {
            columnar_tables: vec!["t".to_owned()],
            ..EngineConfig::default()
        };
        for c in [&config, &columnar] {
            let Err(Error::CheckpointCorrupted { reason, .. }) = open(c, &duplicate) else {
                panic!("a duplicate primary key must fail the open");
            };
            assert!(reason.contains("duplicate"), "{reason}");
            let a = open(c, &valid).unwrap();
            assert_eq!(
                a.coverage(),
                nexdb_core::SnapshotInterval {
                    lower: ts(3),
                    upper: ts(3)
                }
            );
            assert_eq!(a.component(), Some(valid.clone()));
            assert_eq!(a.scan(ts(3)).unwrap().len(), 2);
            assert_eq!(a.allocate_sequence(), 10);
        }
    }

    /// Review 13a-2, 13a-2.6: the install assertion (release builds too) rejects a full-state
    /// entry without a file and one naming a file neither in the current manifest nor written
    /// by the checkpoint; it accepts a carried file and a new one.
    #[test]
    fn the_install_assertion_rejects_entries_without_a_written_file() {
        use nexdb_log::files::{FileId, FileRef};
        use nexdb_log::manifest::FullStateEntry;
        let e = engine_with_table(EngineConfig {
            row_storage: RowStorage::Reference,
            ..EngineConfig::default()
        });
        e.checkpoint().unwrap();
        let current = e.current_manifest();
        let TableComponent::FullState(carried) = current.tables[&TableId::ZERO] else {
            panic!("full-state")
        };
        let entry = |file| TableComponent::FullState(FullStateEntry { file, ..carried });
        let created = std::collections::BTreeSet::from([FileId(9_999)]);
        let check = |c: &TableComponent| {
            check_full_state_file("MANIFEST-x", TableId::ZERO, c, &current, &created)
        };
        let reason = |r: Result<()>| match r {
            Err(Error::CheckpointCorrupted { reason, .. }) => reason,
            other => panic!("{other:?}"),
        };
        assert!(reason(check(&entry(None))).contains("without a file"));
        let stranger = FileRef {
            id: FileId(777),
            len: 48,
            footer_crc: 1,
        };
        assert!(reason(check(&entry(Some(stranger)))).contains("neither in the current"));
        assert_eq!(check(&entry(carried.file)), Ok(()));
        let new = FileRef {
            id: FileId(9_999),
            ..stranger
        };
        assert_eq!(check(&entry(Some(new))), Ok(()));
    }

    /// Dirty tracking (Phase 13a spec): a table without an entry or with an entry without a
    /// file (an upgraded P0 table's synthesized entry) is dirty without mutations; after an
    /// install it is clean until a mutation is applied above its `replay_from`.
    #[test]
    fn dirty_tracking_follows_mutations_and_installs() {
        use nexdb_log::manifest::FullStateEntry;
        let e = engine_with_table(EngineConfig {
            row_storage: RowStorage::Reference,
            ..EngineConfig::default()
        });
        let a = e.authority(TableId::ZERO).unwrap();
        assert_eq!(a.component(), None);
        assert!(a.needs_write());
        e.checkpoint().unwrap();
        let installed = a.component().unwrap();
        assert_eq!(installed.replay_from(), e.visible_ts());
        assert!(!a.needs_write());
        let ts = e.visible_ts();
        let section = e.commit_section().unwrap();
        assert!(!a.begin_checkpoint(ts, 0).dirty);
        drop(section);
        let mut tx = e.begin();
        tx.insert(TableId::ZERO, Row::new(vec![Value::Int64(1)]))
            .unwrap();
        let committed = tx.commit().unwrap().unwrap();
        assert!(a.begin_checkpoint(committed, 1).dirty);
        // A synthesized entry without a file needs a write although nothing was applied.
        let TableComponent::FullState(entry) = installed else {
            panic!()
        };
        let without = TableComponent::FullState(FullStateEntry {
            file: None,
            replay_from: committed,
            ..entry
        });
        a.installed(&without);
        assert!(a.needs_write());
        assert!(a.begin_checkpoint(committed, 1).dirty);
    }

    /// Lock ranks (review 13a-2.7): an acquisition below the highest held rank panics in debug
    /// builds, an equal one only at the authority and leaf ranks is allowed; the manifest mutex
    /// is never taken with a store lock held (review 13a-8).
    #[test]
    #[cfg(debug_assertions)]
    fn lock_ranks_are_checked_in_debug_builds() {
        use crate::locks::{rank, ranked};
        {
            let _a = ranked(rank::AUTHORITY);
            let _b = ranked(rank::AUTHORITY);
            let _leaf = ranked(rank::LEAF);
        }
        let e = engine_with_table(EngineConfig::default());
        let below = std::panic::catch_unwind(|| {
            let _store = ranked(rank::STORE);
            let _commit = ranked(rank::COMMIT);
        });
        assert!(below.is_err(), "rank 4 after rank 5");
        let equal = std::panic::catch_unwind(|| {
            let _a = ranked(rank::STORE);
            let _b = ranked(rank::STORE);
        });
        assert!(equal.is_err(), "equal rank 5");
        let manifest = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _store = e.store_read();
            let _ = crate::authority::lock_manifest(&e.manifest);
        }));
        assert!(manifest.is_err(), "manifest mutex under the store lock");
        // The stack is empty again after the unwinds: a normal checkpoint works.
        e.checkpoint().unwrap();
    }

    /// `gc()` publishes the version horizon it pruned the authorities at (Phase 11 spec, GC);
    /// it never moves back.
    #[test]
    fn gc_publishes_the_version_horizon() {
        let e = engine_with_table(EngineConfig::default());
        let put = |k| {
            let mut tx = e.begin();
            tx.insert(TableId::ZERO, Row::new(vec![Value::Int64(k)]))
                .unwrap();
            tx.commit().unwrap().unwrap()
        };
        let load = || Timestamp::new(e.version_horizon.load(Ordering::Acquire));
        assert_eq!(load(), Timestamp::ZERO, "nothing pruned yet");
        let pinned = put(1);
        let pin = e.begin_read_only();
        put(2);
        assert_eq!(e.gc().horizon, pinned);
        assert_eq!(load(), pinned);
        drop(pin);
        let visible = put(3);
        assert_eq!(e.gc().horizon, visible);
        assert_eq!(load(), visible);
    }

    /// Waiting while another caller holds the maintenance mutex must wait for it instead of
    /// counting the busy mutex as idle maintenance (Phase 4 code review).
    #[test]
    fn waiting_during_a_concurrent_maintenance_round() {
        let e = Engine::create(
            std::sync::Arc::new(nexdb_log::SimVfs::new(1)),
            EngineConfig::default(),
        )
        .unwrap();
        e.create_table(TableDefInput {
            name: "t".to_owned(),
            columns: vec![ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: ColumnId::ZERO,
        })
        .unwrap();
        let (p, _) = e
            .create_projection("p", TableId::ZERO, vec![ColumnId::ZERO])
            .unwrap();
        let mut tx = e.begin();
        tx.insert(TableId::ZERO, Row::new(vec![Value::Int64(1)]))
            .unwrap();
        tx.commit().unwrap();
        let held = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mutex = e.rep_mutex(RepId::Projection(p)).unwrap();
                let _guard = mutex.lock().unwrap();
                held.wait();
                std::thread::sleep(std::time::Duration::from_millis(50));
            });
            held.wait();
            assert!(e.wait_for_coverage(p, e.visible_ts(), std::time::Duration::from_secs(1)));
        });
    }
}

/// The install's derived-entry rules on their own (code review of item 5a, L4): mismatches
/// between the capture and the current manifest, and files this attempt did not create.
#[cfg(all(test, not(loom)))]
mod derived_tests {
    use std::collections::{BTreeMap, BTreeSet};

    use nexdb_core::{IndexId, ProjectionId, Timestamp};
    use nexdb_log::files::{FileId, FileRef};
    use nexdb_log::manifest::{DerivedEntry, DerivedState, ManifestV2, RepKey, SystemEntry};

    use super::{check_derived_file, derived_entry};
    use crate::persist::{CapturedRep, PersistState, RepCapture};

    const KP: RepKey = RepKey::Projection(ProjectionId::ZERO);
    const KI: RepKey = RepKey::Index(IndexId::ZERO);

    fn file(id: u32) -> FileRef {
        FileRef {
            id: FileId(u64::from(id)),
            len: 100 + u64::from(id),
            footer_crc: id,
        }
    }

    fn entry(replay_from: u64, id: u32) -> DerivedState {
        DerivedState::Persisted(DerivedEntry {
            replay_from: Timestamp::new(replay_from),
            file: file(id),
        })
    }

    /// A manifest at 10 whose derived entries are `derived`.
    fn manifest(derived: &[(RepKey, DerivedState)]) -> ManifestV2 {
        ManifestV2 {
            n: 3,
            checkpoint_ts: Timestamp::new(10),
            next_file_id: FileId(100),
            system: SystemEntry {
                replay_from: Timestamp::new(10),
                file: Some(file(1)),
            },
            tables: BTreeMap::new(),
            derived: derived.iter().copied().collect(),
        }
    }

    /// What a capture decided for `key`, having read an entry at `read` (0: none).
    fn captured(key: RepKey, decision: RepCapture, read: u64) -> CapturedRep {
        CapturedRep {
            key,
            decision,
            epoch: 1,
            persisted: PersistState {
                replay_from: Timestamp::new(read),
                file_bytes: 0,
                replay_wal: 0,
                epoch: 1,
            },
            persist: None,
        }
    }

    #[test]
    fn raise_and_keep_need_the_entry_the_capture_read() {
        let c = Timestamp::new(20);
        let none = BTreeMap::new();
        let current = manifest(&[(KP, entry(10, 7)), (KI, DerivedState::RebuildRequired)]);
        // The entries the capture read: kept as is, raised with the file kept.
        assert_eq!(
            derived_entry(&captured(KP, RepCapture::Keep, 10), c, &current, &none),
            Ok(entry(10, 7))
        );
        assert_eq!(
            derived_entry(&captured(KP, RepCapture::Raise, 10), c, &current, &none),
            Ok(entry(20, 7))
        );
        // Mismatches: another `replay_from`, a kind 4 entry, no entry at all.
        for (key, read) in [(KP, 9), (KP, 11), (KI, 10)] {
            for decision in [RepCapture::Keep, RepCapture::Raise] {
                let what = format!("{key:?} {decision:?} read at {read}");
                let r = captured(key, decision, read);
                assert!(derived_entry(&r, c, &current, &none).is_err(), "{what}");
            }
        }
        let empty = manifest(&[]);
        assert!(derived_entry(&captured(KP, RepCapture::Keep, 10), c, &empty, &none).is_err());
        // A write without its file is the same kind of bug; with it, kind 5 at `c`.
        let w = || captured(KI, RepCapture::Write(dummy_root()), 0);
        assert!(derived_entry(&w(), c, &current, &none).is_err());
        let written = BTreeMap::from([(KI, file(9))]);
        assert_eq!(derived_entry(&w(), c, &current, &written), Ok(entry(20, 9)));
        assert_eq!(
            derived_entry(
                &captured(KP, RepCapture::RebuildRequired, 10),
                c,
                &current,
                &none
            ),
            Ok(DerivedState::RebuildRequired)
        );
    }

    /// An index root for `Write` captures (its content is not read here).
    fn dummy_root() -> crate::persist::RepRoot {
        crate::persist::RepRoot::Index(std::sync::Arc::new(crate::index::IndexRoot {
            bitmaps: crate::pmap::PMap::default(),
            dirty: crate::pbitmap::PBitmap::new(),
            dirty_by_ts: crate::pmap::PMap::default(),
            lower: Timestamp::ZERO,
            rows: 0,
        }))
    }

    #[test]
    fn a_kind_5_entry_names_a_file_of_its_kind_from_the_manifest_or_this_attempt() {
        let current = manifest(&[(KP, entry(10, 7)), (KI, entry(10, 8))]);
        let created = BTreeSet::from([FileId(12)]);
        let check = |key, state| check_derived_file("MANIFEST-4", key, state, &current, &created);
        // Carried from the current manifest with its kind, or created by this attempt.
        assert!(check(KP, entry(20, 7)).is_ok());
        assert!(check(KI, entry(10, 8)).is_ok());
        assert!(check(KI, entry(20, 12)).is_ok());
        assert!(check(KP, DerivedState::RebuildRequired).is_ok());
        // A stale file of the same kind, e.g. written by a previous attempt that failed (its id
        // was allocated, its file retired, but never installed): neither referenced nor
        // created by this attempt.
        let e = check(KP, entry(20, 11)).unwrap_err().to_string();
        assert!(e.contains("file 11 neither in the current manifest"), "{e}");
        // The current manifest's file of the other kind (the index's file under the
        // projection), and a referenced file with another length or CRC.
        assert!(check(KP, entry(20, 8)).is_err());
        let mut other = file(7);
        other.len += 1;
        let state = DerivedState::Persisted(DerivedEntry {
            replay_from: Timestamp::new(20),
            file: other,
        });
        assert!(check(KP, state).is_err());
    }

    /// A `RepPersist` that disagrees with the manifest (an engine bug) fails debug builds at
    /// the install; release builds install kind 4 instead of failing every later checkpoint,
    /// and the next checkpoint writes the representation again (code review of item 5a, L4).
    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "the capture read an entry at 1")
    )]
    fn a_persist_mismatch_falls_back_to_rebuild_required_then_writes() {
        use nexdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, Value};
        let e = crate::Engine::create(
            std::sync::Arc::new(nexdb_log::SimVfs::new(1)),
            crate::EngineConfig {
                row_storage: crate::RowStorage::Reference,
                ..crate::EngineConfig::default()
            },
        )
        .unwrap();
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        let (t, _) = e
            .create_table(TableDefInput {
                name: "t".to_owned(),
                columns: vec![col("k"), col("v")],
                primary_key: ColumnId::ZERO,
            })
            .unwrap();
        let put = |k: i64| {
            let mut tx = e.begin();
            tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(k)]))
                .unwrap();
            tx.commit().unwrap();
        };
        put(0);
        e.create_projection("p", t, vec![ColumnId::ZERO, ColumnId::new(1)])
            .unwrap();
        let wait = std::time::Duration::from_secs(10);
        assert!(e.wait_for_coverage(ProjectionId::ZERO, e.visible_ts(), wait));
        e.checkpoint().unwrap();
        let written = e.current_manifest().derived[&KP];
        assert!(written.persisted().is_some());
        // The bug: `RepPersist` names another entry than the manifest's.
        let persist = e
            .projection_state(ProjectionId::ZERO)
            .unwrap()
            .rep
            .control()
            .persist
            .clone();
        persist.set(PersistState {
            replay_from: Timestamp::new(1),
            ..persist.load()
        });
        put(1); // changed, far below the threshold: `Keep` of the entry at 1
        e.checkpoint().unwrap(); // debug builds panic here
        assert_eq!(
            e.current_manifest().derived[&KP],
            DerivedState::RebuildRequired
        );
        assert_eq!(persist.load(), PersistState::default());
        assert_eq!(e.checkpoint_stats().derived_mismatches, 1, "counted");
        e.checkpoint().unwrap();
        let entry = *e.current_manifest().derived[&KP].persisted().unwrap();
        assert_eq!(entry.replay_from, e.visible_ts(), "written again");
    }
}
