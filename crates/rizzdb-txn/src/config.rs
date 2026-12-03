//! Engine configuration (Phase 19 split of `lib.rs`): [`EngineConfig`], the pin policy, the
//! retention budget and the test hooks (`TestHooks`, only with the `testing` feature; the
//! engine reads them through `EngineConfig`'s `test_*` accessors, Phase 29a).

use rizzdb_core::Timestamp;
use rizzdb_log::DurableConfig;

#[cfg(feature = "testing")]
use crate::testing;
use crate::{Clock, Executor, LsmConfig, RepId, RowStorage, SystemClock, conflict, locks};

/// How long snapshots may live (ADR-0017, "Pin policy").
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

/// The retention budget (ADR-0017).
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

/// WAL segment preallocation (Phase 20 exit 6; [`EngineConfig::wal_preallocation`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WalPreallocation {
    /// Preallocate if the file system prefers it (`Vfs::prefers_preallocation`: real files)
    /// and a background executor prepares spare segments (else a rollover would zero-fill a
    /// segment on the commit path).
    #[default]
    Auto,
    /// Always preallocate.
    On,
    /// Never preallocate.
    Off,
}

/// Phase 29a (criterion 4): the engine's reads of the test hooks. Each returns the hook's value
/// with the `testing` feature and the production default without it.
impl EngineConfig {
    /// The batch size of every bounded operation (ADR-0019's work bound,
    /// [`locks::WORK_BOUND`]; tests lower it through `TestHooks::work_batch`).
    #[inline]
    pub fn test_work_batch(&self) -> usize {
        #[cfg(feature = "testing")]
        return self.test.work_batch;
        #[cfg(not(feature = "testing"))]
        locks::WORK_BOUND
    }

    /// The recent-change table's minimum prune budget per commit (ADR-0019; a commit prunes up
    /// to `max(batch, 2 × the entries it records)`, Phase 30a item 9; tests lower it through
    /// `TestHooks::conflict_prune_batch`).
    #[inline]
    pub fn test_conflict_prune_batch(&self) -> usize {
        #[cfg(feature = "testing")]
        return self.test.conflict_prune_batch;
        #[cfg(not(feature = "testing"))]
        conflict::PRUNE_BATCH
    }

    /// Whether the insert-time uniqueness check and the reference authority's apply checks
    /// are skipped (`TestHooks::break_uniqueness`; `false` in production).
    #[inline]
    pub fn test_break_uniqueness(&self) -> bool {
        #[cfg(feature = "testing")]
        return self.test.break_uniqueness;
        #[cfg(not(feature = "testing"))]
        false
    }

    /// Whether a commit drops the tombstone of an updated row's old ordered-index entry
    /// (`TestHooks::skip_index_tombstones`; `false` in production).
    #[inline]
    pub fn test_skip_index_tombstones(&self) -> bool {
        #[cfg(feature = "testing")]
        return self.test.skip_index_tombstones;
        #[cfg(not(feature = "testing"))]
        false
    }

    /// The representation panic to inject (`TestHooks::inject_rep_panic`; `None` in
    /// production).
    #[inline]
    pub fn test_inject_rep_panic(&self) -> Option<(RepId, Timestamp)> {
        #[cfg(feature = "testing")]
        return self.test.inject_rep_panic;
        #[cfg(not(feature = "testing"))]
        None
    }

    /// The authority panic to inject (`TestHooks::inject_authority_panic`; `None` in
    /// production).
    #[inline]
    pub fn test_inject_authority_panic(&self) -> Option<Timestamp> {
        #[cfg(feature = "testing")]
        return self.test.inject_authority_panic;
        #[cfg(not(feature = "testing"))]
        None
    }

    /// Distinct values one index may intern over its lifetime (`TestHooks::max_index_codes`;
    /// `u32::MAX − 1` in production).
    #[inline]
    pub fn test_max_index_codes(&self) -> u32 {
        #[cfg(feature = "testing")]
        return self.test.max_index_codes;
        #[cfg(not(feature = "testing"))]
        {
            u32::MAX - 1
        }
    }

    /// Whether recovery loads persisted indexes (`TestHooks::load_representations`; `true`
    /// in production).
    #[inline]
    pub fn test_load_representations(&self) -> bool {
        #[cfg(feature = "testing")]
        return self.test.load_representations;
        #[cfg(not(feature = "testing"))]
        true
    }

    /// Sets `durable.preallocate` from [`EngineConfig::wal_preallocation`] for `vfs`.
    pub(crate) fn resolve_preallocation(&mut self, vfs: &dyn rizzdb_log::Vfs) {
        self.durable.preallocate = match self.wal_preallocation {
            WalPreallocation::Auto => {
                vfs.prefers_preallocation() && !matches!(self.maintenance, Maintenance::Manual)
            }
            WalPreallocation::On => true,
            WalPreallocation::Off => false,
        };
    }
}

/// Who runs the engine's background maintenance (ADR-0042 decision 1).
#[derive(Clone)]
pub enum Maintenance {
    /// The engine owns a [`WorkerPool`](crate::WorkerPool) of `workers` threads (at least one)
    /// on its clock, with the `maintenance_tick`; shut down when the engine is dropped. The
    /// default, with two workers.
    Background {
        /// Worker threads.
        workers: usize,
    },
    /// Nothing runs in the background: the caller runs `maintain()`, `maintain_storage()`,
    /// `checkpoint()` and `gc()`, and a stalled committer helps (the behaviour without an
    /// executor before Phase 30b).
    Manual,
    /// The tasks run on this executor (shared by several engines, or a test's own); the
    /// engine stops its tasks but does not shut the executor down.
    Executor(std::sync::Arc<dyn Executor>),
}

impl Default for Maintenance {
    fn default() -> Self {
        Maintenance::Background { workers: 2 }
    }
}

impl std::fmt::Debug for Maintenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Maintenance::Background { workers } => f
                .debug_struct("Background")
                .field("workers", workers)
                .finish(),
            Maintenance::Manual => f.write_str("Manual"),
            Maintenance::Executor(_) => f.write_str("Executor(..)"),
        }
    }
}

/// Engine configuration.
#[derive(Clone)]
pub struct EngineConfig {
    /// Durable layer configuration (`durable.preallocate` is set from
    /// [`EngineConfig::wal_preallocation`] when the engine is created or opened).
    pub durable: DurableConfig,
    /// WAL segment preallocation (Phase 20 exit 6, adopted): `Auto` (the default) preallocates
    /// when the file system prefers it (real files) and a background executor prepares the
    /// spare segments off the commit path.
    pub wal_preallocation: WalPreallocation,
    /// Queue capacity of each commit-stream subscription (ADR-0003).
    pub stream_capacity: usize,
    /// Who runs the background maintenance tasks (ADR-0042 decision 1): by default an owned
    /// [`WorkerPool`](crate::WorkerPool) of two workers; `Manual` means callers run
    /// `maintain()`.
    pub maintenance: Maintenance,
    /// The fallback tick of an owned pool (`Maintenance::Background`): every parked task runs
    /// at least this often (default 100 ms, clock seam; ADR-0042 decision 2). An executor
    /// passed with `Maintenance::Executor` keeps its own.
    pub maintenance_tick: std::time::Duration,
    /// The GC task's interval (ADR-0042 decision 3): with a background executor, a GC pass
    /// runs when at least this long has passed since the last pass ended and a commit, a pin
    /// release or a schema change happened since (default 1 s, clock seam).
    pub gc_interval: std::time::Duration,
    /// Where the engine reports background failures, recoveries and a failed close by drop
    /// (ADR-0042 decision 5); default [`StderrSink`](crate::StderrSink), one line each.
    pub events: std::sync::Arc<dyn crate::EventSink>,
    /// Phase 15: names of tables created column-primary under `RowStorage::Lsm` (mixed
    /// databases); `Unsupported` under `RowStorage::Reference`. A name in `test.columnar_tables`
    /// wins. Persisted in the catalog (unlike `columnar_tables`): reopening needs no list.
    pub column_primary_tables: Vec<String>,
    /// Records lock wait and hold times per lock class (ADR-0019; measurement only). Off by
    /// default: recording costs about 9 % of saturated commit throughput (Phase 8 review);
    /// the bench turns it on explicitly.
    pub lock_stats: bool,
    /// Snapshot age limits (ADR-0017).
    pub pin_policy: PinPolicy,
    /// Monotonic time for pin ages and timeouts (ADR-0017 clock seam); tests pass a
    /// [`SimClock`](crate::SimClock).
    pub clock: std::sync::Arc<dyn Clock>,
    /// How long a forced query waits for a representation being rebuilt after a failure to
    /// re-attach before it returns `NotCovered` (default 100 ms, clock seam; ADR-0016
    /// amendment 8).
    pub reattach_wait: std::time::Duration,
    /// Backoff before the `k`-th consecutive rebuild attempt of a representation:
    /// `rebuild_backoff × 2^(k−1)` (default 10 ms, clock seam).
    pub rebuild_backoff: std::time::Duration,
    /// Consecutive failed attempts (disconnects, build panics) after which a representation
    /// is `Failed` until a rebuild request or a reopen (default 5).
    pub max_rebuilds: u32,
    /// The longest a committer waits for a maintenance install (a handover attach, an index
    /// prune install) that is waiting for the commit mutex (default 2 ms, clock seam; ADR-0016
    /// amendment 10).
    pub maintenance_priority_wait: std::time::Duration,
    /// The longest a handover's catch-up keeps committers slowed (each waits up to
    /// `maintenance_priority_wait` per commit) once commits arrive faster than it applies
    /// them; then the attach takes what is left (default 200 ms, clock seam; ADR-0016
    /// amendment of Phase 69).
    pub catch_up_slowdown: std::time::Duration,
    /// The tiered merge policy of the delta runs of LSM memtables (Phase 11 spec, "Delta
    /// log").
    pub run_merge_policy: rizzdb_lsm::memtable::RunMergePolicy,
    /// How new tables store their rows (Phase 13b; default [`RowStorage::Lsm`] since item 7).
    /// A database's existing tables keep their kind (mixed databases).
    pub row_storage: RowStorage,
    /// LSM settings (Phase 13b).
    pub lsm: LsmConfig,
    /// The most rows a batch of a batch stream holds (`Txn::table_columns`, `Txn::rows`;
    /// Phase 21 spec, "Streaming"; default 8 192).
    pub stream_batch_rows: usize,
    /// **Test only:** test hooks and fault injection, separate from tuning (Phase 19 spec,
    /// exit 4). Only with the `testing` feature (Phase 29a): build an `EngineConfig` with
    /// `..Default::default()`; the engine reads it through the `test_*` accessors.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub test: TestHooks,
}

/// **Test only:** the test-only and fault-injection settings of [`EngineConfig`] (Phase 19
/// spec, exit 4); `rizzdb-bench` sets `work_batch` and `load_representations` for measurements.
/// The default is the production behavior.
#[cfg(feature = "testing")]
#[doc(hidden)]
#[derive(Clone)]
pub struct TestHooks {
    /// **Test only:** names of tables whose authority is the append-only columnar test
    /// authority (Phase 8), which supports inserts only. Not persisted: reopening a database
    /// must pass the same list.
    pub columnar_tables: Vec<String>,
    /// **Test only:** the recent-change table's minimum prune budget per commit (default
    /// 1 024, ADR-0019; a commit prunes up to `max(batch, 2 × the entries it records)`, Phase
    /// 30a item 9); tests lower it so prunes stop inside a commit's entries.
    pub conflict_prune_batch: usize,
    /// **Test only:** the batch size of every bounded operation (chunked reads, GC steps,
    /// prunes, checkpoint reads; default [`locks::WORK_BOUND`], ADR-0019); tests lower it.
    pub work_batch: usize,
    /// **Test only:** skips the insert-time uniqueness check and the reference authority's
    /// apply checks, so a test can commit a record that breaks a row-level rule (the shadow
    /// validator test, Phase 10 spec).
    pub break_uniqueness: bool,
    /// **Test only** (Phase 30a item 15): a commit writes no tombstone for the old entry of a
    /// row it updates in an ordered index (the delta keeps its new entry only), so the old
    /// entry stays visible and names a row whose tuple moved: the engine bug that the
    /// ordered reads' debug recheck catches. The reference authority's own delta check
    /// refuses such a commit in debug builds; tests use an LSM table.
    pub skip_index_tombstones: bool,
    /// **Test only:** panics inside that representation's synchronous apply of that commit,
    /// after half of its mutations were appended (Phase 11 spec, "Failure semantics"); the
    /// representation is disconnected and rebuilt, the commit succeeds. At a timestamp that
    /// recovery replays into a loaded representation (Phase 14), the replay apply panics and
    /// the representation is rebuilt instead of attached ("replay panic"). Requires `panic =
    /// "unwind"` (the workspace default): under `abort` a representation panic aborts the
    /// process and recovery rebuilds the representation.
    pub inject_rep_panic: Option<(RepId, Timestamp)>,
    /// **Test only:** panics inside the authority apply of that commit, which poisons the
    /// engine (ADR-0016: only an authority failure poisons).
    pub inject_authority_panic: Option<Timestamp>,
    /// **Test only:** distinct values one index may intern over its lifetime (default and
    /// maximum `u32::MAX − 1`, Phase 11 spec `ValueCodes`); exceeding it is a failed apply,
    /// which disconnects the index (or a failed build).
    pub max_index_codes: u32,
    /// **Test only:** read-error injection for one table ([`testing::ReadFaults`], Phase 13b
    /// item 1); `None` (the default) injects nothing.
    pub read_faults: Option<std::sync::Arc<testing::ReadFaults>>,
    /// **Measurement only:** load persisted indexes at recovery (default
    /// `true`, Phase 14). `false` treats every derived entry as `rebuild-required`: every
    /// representation is rebuilt through the handover after open (exit criterion 3's
    /// comparison).
    ///
    /// **Destructive** (code review of item 6, L6): when the open replays a WAL tail (or
    /// otherwise re-persists), the re-persist installs every representation as
    /// `rebuild-required` and retires its persisted file, and without a re-persist the first
    /// checkpoint after the rebuild replaces it; a later open with `true` finds no file to load
    /// until the rebuilt representations are persisted again.
    pub load_representations: bool,
    /// **Test only:** runs after each index root a facet read captures
    /// ([`testing::FacetCaptureHook`], Phase 24); `None` (the default) runs nothing.
    pub facet_capture: Option<std::sync::Arc<testing::FacetCaptureHook>>,
}

#[cfg(feature = "testing")]
impl Default for TestHooks {
    fn default() -> Self {
        Self {
            columnar_tables: Vec::new(),
            conflict_prune_batch: conflict::PRUNE_BATCH,
            work_batch: locks::WORK_BOUND,
            break_uniqueness: false,
            skip_index_tombstones: false,
            inject_rep_panic: None,
            inject_authority_panic: None,
            max_index_codes: u32::MAX - 1,
            read_faults: None,
            load_representations: true,
            facet_capture: None,
        }
    }
}

#[cfg(feature = "testing")]
impl std::fmt::Debug for TestHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestHooks")
            .field("columnar_tables", &self.columnar_tables)
            .field("conflict_prune_batch", &self.conflict_prune_batch)
            .field("work_batch", &self.work_batch)
            .field("break_uniqueness", &self.break_uniqueness)
            .field("skip_index_tombstones", &self.skip_index_tombstones)
            .field("inject_rep_panic", &self.inject_rep_panic)
            .field("inject_authority_panic", &self.inject_authority_panic)
            .field("max_index_codes", &self.max_index_codes)
            .field("read_faults", &self.read_faults)
            .field("load_representations", &self.load_representations)
            .field("facet_capture", &self.facet_capture)
            .finish()
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            durable: DurableConfig::default(),
            stream_capacity: 65_536,
            maintenance: Maintenance::default(),
            maintenance_tick: crate::executor::DEFAULT_TICK,
            gc_interval: std::time::Duration::from_secs(1),
            events: std::sync::Arc::new(crate::StderrSink),
            wal_preallocation: WalPreallocation::default(),
            column_primary_tables: Vec::new(),
            lock_stats: false,
            pin_policy: PinPolicy::default(),
            clock: std::sync::Arc::new(SystemClock::new()),
            reattach_wait: std::time::Duration::from_millis(100),
            rebuild_backoff: std::time::Duration::from_millis(10),
            max_rebuilds: 5,
            maintenance_priority_wait: std::time::Duration::from_millis(2),
            catch_up_slowdown: std::time::Duration::from_millis(200),
            run_merge_policy: rizzdb_lsm::memtable::RunMergePolicy::default(),
            row_storage: RowStorage::default(),
            lsm: LsmConfig::default(),
            stream_batch_rows: 8_192,
            #[cfg(feature = "testing")]
            test: TestHooks::default(),
        }
    }
}

impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("EngineConfig");
        d.field("durable", &self.durable)
            .field("stream_capacity", &self.stream_capacity)
            .field("maintenance", &self.maintenance)
            .field("maintenance_tick", &self.maintenance_tick)
            .field("gc_interval", &self.gc_interval)
            .field("column_primary_tables", &self.column_primary_tables)
            .field("lock_stats", &self.lock_stats)
            .field("pin_policy", &self.pin_policy)
            .field("clock", &self.clock)
            .field("reattach_wait", &self.reattach_wait)
            .field("rebuild_backoff", &self.rebuild_backoff)
            .field("max_rebuilds", &self.max_rebuilds)
            .field("maintenance_priority_wait", &self.maintenance_priority_wait)
            .field("catch_up_slowdown", &self.catch_up_slowdown)
            .field("run_merge_policy", &self.run_merge_policy)
            .field("row_storage", &self.row_storage)
            .field("lsm", &self.lsm)
            .field("stream_batch_rows", &self.stream_batch_rows);
        #[cfg(feature = "testing")]
        d.field("test", &self.test);
        d.finish()
    }
}
