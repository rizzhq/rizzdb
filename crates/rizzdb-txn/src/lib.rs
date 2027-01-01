//! Transactions for RizzDB (ADR-0003, ADR-0005, docs/internals/mvcc-and-transactions.md, docs/internals/storage-and-wal.md): the per-table authorities behind
//! the [`TableReader`], [`ApplySink`], [`DurableComponent`] and [`Gc`] traits, the serialized
//! commit section on top of the durable layer, snapshot pins and version GC.
//!
//! Lock order: storage gate (rank 0) → checkpoint-run mutex → GC mutex → maintenance mutexes →
//! bulk gate → commit mutex → storage maintenance → segment I/O (keyed by ascending `IndexId`) →
//! manifest mutex → authority lock → LSM → root cells → segment state → segment published →
//! table/row lock shards (keyed by ascending shard index) → wait graph → leaves (registry,
//! subscription queues, index builds), as ranks checked in debug and `shuttle` builds
//! ([`locks::rank`]); the manifest mutex is never taken with a commit, store or authority lock
//! held. An authority lock is never held together with an index lock; the pin keeps `read_ts`
//! readable.
//!
//! ## State Machines and Gates
//!
//! 1. **Engine lifecycle & storage gate (`crate::close::CloseState`):** `Open -> Poisoned | Closed`
//!    (`poisoned` + `closed` flags + re-entrant per-thread `RwLock` barrier at rank 0). Guards
//!    every storage/help/checkpoint/maintenance entry point and prevents WAL appends after poison
//!    or close (`docs/internals/mvcc-and-transactions.md`).
//! 2. **Commit fence & bulk gate (`crate::commit_fence::CommitFence`, `CommitPipeline::bulk_gate`):**
//!    Shared `bulk_gate` (rank 4) for normal/DDL commits (`CommitSection`, rank 5); exclusive
//!    `bulk_gate` + drained section for direct manifest installs (`bulk_load`, `docs/internals/storage-and-wal.md`).
//! 3. **Group-commit pipeline (`crate::pipeline::LeaderState` + `CommitPipeline`):**
//!    `assigned_ts` → durability leader `fsync` (`durable_ts`) → flat-combining publish
//!    (`visible_ts`, `ADR-0023`).
//! 4. **Catalog & index lifecycle (`crate::catalog::Lifecycle`, `RootCell<CatalogSnapshot>`):**
//!    `Created -> Ready | Failed | Dropped` published atomically on `CommitSection` (`ADR-0060`).
//! 5. **Ordered-index online builds (`IndexBuilds`, `crate::build::Phase`):**
//!    Single leaf-locked map `IndexId -> Active(BuildJob) | Failed(Error)` tracking
//!    `Start -> Backfill -> MergeSpills -> CatchUp -> Install -> Ready` (`docs/internals/indexes-and-segments.md`).
//! 6. **Derived index segment stores (`BitmapSegmentStore`, `JsonBitmapStore`, `FtsStore`):**
//!    Manifest-registered base + delta `.seg` files and bounded signed deltas (`ADR-0083`).
//! 8. **LSM table memtable & flush (`crate::lsm::memtable`, `crate::lsm::flush`):**
//!    `Active -> Frozen -> Flushing -> Installed` coordinated with `Manifest` (rank 8) and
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
mod chunked_publish;
pub mod clock;
mod close;
mod commit_fence;
mod commit_guard;
mod config;
mod conflict;
mod ddl;
mod engine;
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
pub use txn::spill::{
    IdSpillBuffer, OwnedSpillReader, RowSpillBuffer, SpillFile, SpillReader, SpillSegment,
};
pub use txn::{
    CommitTrace, OwnedTxn, ProjectedRow, ReadTxn, ResolvedCatalogObject, SequenceAccessor,
    SnapshotEvalResources, StatementGuard, Txn, TxnKind, TxnSavepoint,
};
pub use verify::{ScrubReport, VerifyFinding, VerifyFindingKind, VerifyOptions, VerifyReport};

use rizzdb_core::{Result, TableId, Timestamp};
pub use rizzdb_log::{InvalidRecordPolicy, Truncation};
use rizzdb_log::{RecoveryReport, Vfs};

/// Whether this build has the `testing` feature: test hooks, probes, oracles and the columnar
/// test authority are compiled in, and the environment switches [`STORAGE_VAR`] and
/// [`LSM_TINY_VAR`] are read. A measurement reports it (`testing: on|off`).
pub const BUILT_WITH_TESTING: bool = cfg!(feature = "testing");

use crate::catalog::CatalogSnapshot;
use rizzdb_sync::sync::{Arc, AtomicBool, AtomicU64, Ordering};

pub(crate) use commit_guard::{CommitGuard, CommitSection, PoisonOnUnwind};
pub use engine::Engine;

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
    /// Engine-managed persistent dynamic JSON path bitmap indexes (`docs/internals/indexes-and-segments.md`).
    pub(crate) json_bitmaps: json_bitmap::JsonBitmapStore,
    /// Engine-wide catalog of committed `.blb` out-of-row blob files (`ADR-0089`).
    pub(crate) blobs: std::sync::Arc<blobs::BlobCatalog>,
    /// Shared out-of-row blob reader backed by the engine's `CheckedVfs` (`ADR-0089`).
    pub(crate) blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
    /// Sharded in-memory row-lock table (`ADR-0082`).
    pub(crate) row_locks: std::sync::Arc<lock_table::RowLockTable>,
    /// Process-unique monotonic engine instance identity (`docs/internals/query-execution.md`).
    engine_id: u64,
    /// Per-engine 128-bit hash seed drawn once from `Vfs::random_u64()` (`ADR-0011`, `ADR-0105`).
    hash_seed: (u64, u64),
    /// Monotonic per-engine counter mixed with `hash_seed` to derive per-statement table seeds.
    stmt_nonce: std::sync::atomic::AtomicU64,
    /// Per-engine SQL plan and write-template caches owned by this engine instance (`docs/internals/query-execution.md`).
    sql_caches: std::sync::OnceLock<Box<dyn std::any::Any + Send + Sync>>,
    /// Per-column native `JSONB` path-level planner statistics populated by `ANALYZE` (`docs/internals/query-execution.md`).
    pub(crate) jsonb_stats: rizzdb_sync::locks::RankedEngineMutex<
        rizzdb_core::FxMap<
            (TableId, rizzdb_core::ColumnId),
            std::sync::Arc<rizzdb_core::JsonbPathStats>,
        >,
        { locks::rank::LEAF },
    >,
    /// The close's `closed` flag and storage gate (docs/internals/mvcc-and-transactions.md; `crate::close`).
    pub(crate) close: close::CloseState,
    /// The directory's lock (docs/internals/storage-and-wal.md and docs/internals/mvcc-and-transactions.md), taken before any other file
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
    /// Maintenance installs waiting for the commit mutex (maintenance priority, docs/internals/mvcc-and-transactions.md
    /// amendment 10); committers wait on `priority_gate` while it is nonzero.
    pub(crate) maintenance_waiting: std::sync::atomic::AtomicUsize,
    /// Notified when a waiting maintenance install got the commit mutex.
    priority_gate: (
        rizzdb_sync::locks::RankedEngineMutex<(), { locks::rank::LEAF }>,
        rizzdb_sync::sync::EngineCondvar,
    ),
    /// `true` while a chunked commit (`ADR-0081`) has been popped from `section.queue` and is
    /// streaming into authorities outside `CommitSection`; notified when `visible_ts` advances.
    chunked_publish: (
        rizzdb_sync::locks::RankedEngineMutex<bool, { locks::rank::LEAF }>,
        rizzdb_sync::sync::EngineCondvar,
    ),
    /// Shared by commit sections; held exclusively only while a direct-run bulk load installs its
    /// manifest edit and advances the commit watermarks atomically (rank `BULK_GATE`, docs/internals/storage-and-wal.md).
    pub(crate) bulk_gate: rizzdb_sync::locks::RankedRwLock<(), { locks::rank::BULK_GATE }>,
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
struct Representations {
    /// Per representation, the maintenance mutex (`try_lock`): a task and a caller of
    /// `maintain()` never maintain the same representation at once; the only structural
    /// setter of index bits holds it.
    maintenance: std::sync::Mutex<
        std::collections::BTreeMap<
            RepId,
            std::sync::Arc<rizzdb_sync::locks::RankedEngineMutex<(), { locks::rank::MAINTENANCE }>>,
        >,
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
    gc: rizzdb_sync::locks::RankedEngineMutex<(), { locks::rank::GC }>,
    retention: RetentionCounters,
    next_txn_id: AtomicU64,
}

/// [`EngineInner`]'s checkpoint state.
struct Checkpoints {
    /// The checkpoint-run mutex (rank 1): serializes `checkpoint()` calls for their whole
    /// duration; taken by nothing else. Checkpoints read rows from a maintenance pin outside
    /// the commit section.
    checkpoint_run: rizzdb_sync::locks::RankedEngineMutex<(), { locks::rank::CHECKPOINT_RUN }>,
    /// The manifest mutex (rank 8; docs/internals/mvcc-and-transactions.md's single writer of manifests): held for id
    /// allocation, an install and cleanup, never while a commit, store or authority lock is
    /// held; the commit section never takes it.
    manifest: crate::authority::ManifestMutex,
    /// `wal_appended` at the last checkpoint capture (the checkpoint task's WAL-volume rule).
    pub(crate) checkpoint_wal_mark: std::sync::atomic::AtomicU64,
    /// Steps of the last checkpoint capture (tables + representations; work-bound test).
    #[cfg(feature = "testing")]
    capture_steps: std::sync::atomic::AtomicU64,
}

/// [`EngineInner`]'s executor and background tasks.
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
    /// The GC task's due rule (docs/internals/storage-and-wal.md; a leaf lock, never held across a pass).
    gc_task: rizzdb_sync::locks::RankedMutex<retention::GcTaskState, { locks::rank::LEAF }>,
    /// Incremental background checksum scrubbing state and counters.
    scrub: verify::ScrubState,
    /// The tasks' unresolved failures (docs/internals/storage-and-wal.md).
    errors: events::BackgroundErrors,
    /// What the tasks' last steps found (`Engine::settle`).
    settle: settle::SettleState,
}

/// Ranked mutex guarding one online index build job (`rank::MAINTENANCE`, `ADR-0019`).
pub(crate) type BuildJobMutex =
    rizzdb_sync::locks::RankedEngineMutex<build::BuildJob, { locks::rank::MAINTENANCE }>;

/// State of an ordered-index online build (`crate::build`): either actively building or failed
/// with the terminal error `wait_index_ready` returns.
enum IndexBuildEntry {
    Active(std::sync::Arc<BuildJobMutex>),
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
        job: std::sync::Arc<BuildJobMutex>,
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
    ) -> Option<std::sync::Arc<BuildJobMutex>> {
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
    ) -> Vec<std::sync::Arc<BuildJobMutex>> {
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
    /// **Test only:** run during online verification (`crate::verify`).
    verify_hook: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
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
    /// Version garbage collection (docs/internals/storage-and-wal.md).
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
    /// Process-unique monotonic engine instance identity (`docs/internals/query-execution.md`).
    #[must_use]
    pub fn engine_id(&self) -> u64 {
        self.engine_id
    }

    /// Returns the engine's 128-bit `Vfs::random_u64()` hash seed (`ADR-0011`, `ADR-0105`).
    #[must_use]
    pub fn hash_seed(&self) -> (u64, u64) {
        self.hash_seed
    }

    /// Derives the next deterministic per-statement 128-bit hash seed (`ADR-0011`, `ADR-0105`).
    #[must_use]
    pub fn next_stmt_hash_seed(&self) -> (u64, u64) {
        let nonce = self
            .stmt_nonce
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        rizzdb_core::hash::derive_stmt_seed(self.hash_seed, nonce)
    }

    /// Returns a random `u64` source backed by the engine's [`rizzdb_log::Vfs::random_u64`]
    /// (`StdVfs` / ephemeral `SimVfs` OS CSPRNG in production, deterministic stream under
    /// `SimVfs::new(seed)`; `ADR-0011`).
    #[must_use]
    pub fn random_u64_source(&self) -> std::sync::Arc<dyn Fn() -> u64 + Send + Sync> {
        let vfs = std::sync::Arc::clone(&self.vfs);
        std::sync::Arc::new(move || vfs.random_u64())
    }

    /// Lazily initializes and returns the engine-owned SQL cache container (`docs/internals/query-execution.md`).
    pub fn sql_caches<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> Option<&T> {
        self.sql_caches
            .get_or_init(|| Box::new(init()))
            .downcast_ref::<T>()
    }

    /// Installs refreshed native `JSONB` path-level statistics for `(table, col)` (`docs/internals/query-execution.md`).
    pub fn set_jsonb_path_stats(
        &self,
        table: TableId,
        col: rizzdb_core::ColumnId,
        stats: std::sync::Arc<rizzdb_core::JsonbPathStats>,
    ) {
        self.jsonb_stats.lock().insert((table, col), stats);
    }

    /// Removes all cached `JSONB` path-level statistics for `table` (`docs/internals/query-execution.md`).
    pub fn clear_table_jsonb_path_stats(&self, table: TableId) {
        self.jsonb_stats.lock().retain(|&(t, _), _| t != table);
    }

    /// Returns the most recently analyzed `JSONB` path-level statistics for `(table, col)`, if any.
    #[must_use]
    pub fn jsonb_path_stats(
        &self,
        table: TableId,
        col: rizzdb_core::ColumnId,
    ) -> Option<std::sync::Arc<rizzdb_core::JsonbPathStats>> {
        self.jsonb_stats.lock().get(&(table, col)).cloned()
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
        let _bulk = take_bulk_read.then(|| self.commit.bulk_gate.read());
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
        *self.commit.chunked_publish.0.lock()
    }

    pub(crate) fn wait_chunked_publish_done(&self) {
        let mut guard = self.commit.chunked_publish.0.lock();
        while *guard && !self.close.is_poisoned() {
            guard = guard.wait(&self.commit.chunked_publish.1);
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
        let _guard = self.commit.chunked_publish.0.lock();
        self.commit.chunked_publish.1.notify_all();
    }

    /// Guard that poisons the engine lifecycle if the current scope unwinds.
    pub(crate) fn poison_on_unwind(&self) -> PoisonOnUnwind<'_> {
        PoisonOnUnwind(self.close.poison_flag())
    }

    /// All three segmented derived-index stores as object-safe [`seg_store::DerivedIndexStore`]
    /// trait objects (`docs/internals/indexes-and-segments.md`).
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
            first = self.tasks.errors.lock().first_error();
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
    /// `maintenance_priority_wait` (clock seam), then returns regardless (docs/internals/mvcc-and-transactions.md amendment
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
            let mut guard = mutex.lock();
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
                guard = guard
                    .wait_timeout(condvar, deadline.saturating_since(now))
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
        let _guard = self.commit.priority_gate.0.lock();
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

    /// A committed table, if it exists (one catalog snapshot load).
    pub(crate) fn table(
        &self,
        table: crate::catalog::CommittedTableId,
    ) -> Option<std::sync::Arc<Table>> {
        self.catalog_snapshot().tables.get(&table.raw()).cloned()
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
