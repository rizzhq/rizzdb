//! Engine configuration: [`EngineConfig`], the pin policy, the retention budget and the test
//! hooks (`TestHooks`, only with the `testing` feature; the engine reads them through
//! `EngineConfig`'s `test_*` accessors).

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

/// WAL segment preallocation ([`EngineConfig::wal_preallocation`]).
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

/// The engine's reads of the test hooks. Each returns the hook's value with the `testing`
/// feature and the production default without it.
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
    /// to `max(batch, 2 × the entries it records)`; tests lower it through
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

    /// Whether `UPDATE` and `DELETE` skip automatic row locking (`TestHooks::skip_dml_row_locks`;
    /// `false` in production). Used only by the single-threaded `rizzdb_model` differential
    /// harness that interleaves multiple open transactions on one OS thread.
    #[inline]
    pub fn test_skip_dml_row_locks(&self) -> bool {
        #[cfg(feature = "testing")]
        return self.test.skip_dml_row_locks;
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

    /// Distinct live values one bitmap-index position may intern (`EngineConfig::max_index_codes`,
    /// overridden when `TestHooks::max_index_codes` is lowered below `u32::MAX − 1`).
    #[inline]
    pub fn effective_max_index_codes(&self) -> u32 {
        let base = self.max_index_codes.min(u32::MAX - 1);
        #[cfg(feature = "testing")]
        if self.test.max_index_codes < u32::MAX - 1 {
            return self.test.max_index_codes;
        }
        base
    }

    /// Alias of [`Self::effective_max_index_codes`] used by index build and recovery sites.
    #[inline]
    pub fn test_max_index_codes(&self) -> u32 {
        self.effective_max_index_codes()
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

/// Who runs the engine's background maintenance (docs/internals/storage-and-wal.md).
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
    /// `checkpoint()` and `gc()`, and a stalled committer helps.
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
    /// WAL segment preallocation: `Auto` (the default) preallocates when the file system
    /// prefers it (real files) and a background executor prepares the spare segments off the
    /// commit path.
    pub wal_preallocation: WalPreallocation,
    /// Queue capacity of each commit-stream subscription (ADR-0003).
    pub stream_capacity: usize,
    /// Who runs the background maintenance tasks (docs/internals/storage-and-wal.md): by default an owned
    /// [`WorkerPool`](crate::WorkerPool) of two workers; `Manual` means callers run
    /// `maintain()`.
    pub maintenance: Maintenance,
    /// The fallback tick of an owned pool (`Maintenance::Background`): every parked task runs
    /// at least this often (default 100 ms, clock seam; docs/internals/storage-and-wal.md). An executor
    /// passed with `Maintenance::Executor` keeps its own.
    pub maintenance_tick: std::time::Duration,
    /// The GC task's interval (docs/internals/storage-and-wal.md): with a background executor, a GC pass
    /// runs when at least this long has passed since the last pass ended and a commit, a pin
    /// release or a schema change happened since (default 1 s, clock seam).
    pub gc_interval: std::time::Duration,
    /// Where the engine reports background failures, recoveries and a failed close by drop
    /// (docs/internals/storage-and-wal.md); default [`StderrSink`](crate::StderrSink), one line each.
    pub events: std::sync::Arc<dyn crate::EventSink>,
    /// Names of tables created column-primary under `RowStorage::Lsm` (mixed databases);
    /// `Unsupported` under `RowStorage::Reference`. Persisted in the catalog: reopening needs no
    /// list.
    pub column_primary_tables: Vec<String>,
    /// Records lock wait and hold times per lock class (ADR-0019; measurement only). Off by
    /// default: recording costs about 9 % of saturated commit throughput; the bench turns it
    /// on explicitly.
    pub lock_stats: bool,
    /// Snapshot age limits (ADR-0017).
    pub pin_policy: PinPolicy,
    /// Monotonic time for pin ages and timeouts (ADR-0017 clock seam); tests pass a
    /// [`SimClock`](crate::SimClock).
    pub clock: std::sync::Arc<dyn Clock>,
    /// How long a forced query waits for a representation being rebuilt after a failure to
    /// re-attach before it returns `NotCovered` (default 100 ms, clock seam; docs/internals/mvcc-and-transactions.md
    /// amendment 8).
    pub reattach_wait: std::time::Duration,
    /// Backoff before the `k`-th consecutive rebuild attempt of a representation:
    /// `rebuild_backoff × 2^(k−1)` (default 10 ms, clock seam).
    pub rebuild_backoff: std::time::Duration,
    /// Consecutive failed attempts (disconnects, build panics) after which a representation
    /// is `Failed` until a rebuild request or a reopen (default 5).
    pub max_rebuilds: u32,
    /// The longest a committer waits for a maintenance install (a handover attach, an index
    /// prune install) that is waiting for the commit mutex (default 2 ms, clock seam; docs/internals/mvcc-and-transactions.md
    /// amendment 10).
    pub maintenance_priority_wait: std::time::Duration,
    /// The longest a handover's catch-up keeps committers slowed (each waits up to
    /// `maintenance_priority_wait` per commit) once commits arrive faster than it applies
    /// them; then the attach takes what is left (default 200 ms, clock seam; docs/internals/mvcc-and-transactions.md
    /// amendment).
    pub catch_up_slowdown: std::time::Duration,
    /// The tiered merge policy of the delta runs of LSM memtables.
    pub run_merge_policy: rizzdb_lsm::memtable::RunMergePolicy,
    /// How new tables store their rows (default [`RowStorage::Lsm`]). A database's existing
    /// tables keep their kind (mixed databases).
    pub row_storage: RowStorage,
    /// LSM settings.
    pub lsm: LsmConfig,
    /// Optional explicit per-component fixed memory shares (`ADR-0088`). When `None`, derived
    /// from [`LsmConfig::memory_shares`] (`37.5%` cache, `18.75%` write buffer, `12.5%` index
    /// deltas, `12.5%` query pool, `6.25%` each for resident meta, txn spill, and maintenance).
    pub memory_shares: Option<rizzdb_core::MemoryShares>,
    /// Maximum distinct live values per bitmap-index position (`16_777_216` default, capped at
    /// `u32::MAX − 1`; exceeding it fails the build or disconnects the index without panicking).
    pub max_index_codes: u32,
    /// Soft per-bitmap-index dirty-set byte bound (default `64 MiB`; ADR-0017): when a protected
    /// snapshot holds `version_horizon` and an attached bitmap index's dirty-set footprint still
    /// exceeds this bound after pruning at `version_horizon`, maintenance sheds `D` by pruning the
    /// index up to `visible_ts` (advancing `IndexRoot::lower` while keeping the protected snapshot
    /// alive via table fallback).
    pub max_index_dirty_bytes: u64,
    /// The most rows a batch of a batch stream holds (`Txn::table_columns`, `Txn::rows`;
    /// default 8 192).
    pub stream_batch_rows: usize,
    /// In-memory write-set byte threshold above which a transaction spills sorted runs to private
    /// temporary files and commits via chunked WAL frames (default `4 MiB`; ADR-0081).
    pub write_set_spill_bytes: usize,
    /// Optional hard cap on total encoded write-set bytes of one transaction (`None`: bounded by
    /// disk; ADR-0081). Exceeding it fails with `Error::TransactionTooLarge`.
    pub max_transaction_bytes: Option<u64>,
    /// Maximum individual row locks one transaction may hold on a single table before escalating
    /// to one table-level lock of the same mode (default 64 000; ADR-0082).
    pub max_row_locks_per_transaction: usize,
    /// Byte threshold above which non-key `Text`, `Json`, and `Bytes` values are stored out-of-row
    /// in `.blb` blob files (default `4 KiB`; ADR-0089).
    pub inline_value_threshold: usize,
    /// Rate-limited background checksum scrubbing configuration (disabled by default; enable in
    /// long-running servers to detect latent bit-rot before a read hits it).
    pub scrub: ScrubConfig,
    /// **Test only:** test hooks and fault injection, separate from tuning. Only with the
    /// `testing` feature: build an `EngineConfig` with `..Default::default()`; the engine
    /// reads it through the `test_*` accessors.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub test: TestHooks,
}

/// Configuration for rate-limited background checksum scrubbing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrubConfig {
    /// Whether the background scrub task is spawned when background maintenance is active.
    pub enabled: bool,
    /// Minimum pause between consecutive scrub steps (and full-pass cadence floor).
    pub interval: std::time::Duration,
    /// Maximum scrub read throughput in bytes per second (`0` = unlimited).
    pub bytes_per_sec: u64,
    /// Maximum number of files verified per incremental `scrub_step`.
    pub max_files_per_step: usize,
}

impl Default for ScrubConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval: std::time::Duration::from_secs(60),
            bytes_per_sec: 16 << 20,
            max_files_per_step: 4,
        }
    }
}

/// Default `EngineConfig::max_index_codes` (`16_777_216` live distinct values per index position).
pub const DEFAULT_MAX_INDEX_CODES: u32 = 16_777_216;

/// Default `EngineConfig::max_index_dirty_bytes` (`64 MiB`).
pub const DEFAULT_MAX_INDEX_DIRTY_BYTES: u64 = 64 << 20;

/// Default `EngineConfig::write_set_spill_bytes` (`4 MiB`; ADR-0081).
pub const DEFAULT_WRITE_SET_SPILL_BYTES: usize = 4 << 20;

/// Default `EngineConfig::max_row_locks_per_transaction` (ADR-0082).
pub const DEFAULT_MAX_ROW_LOCKS_PER_TRANSACTION: usize = 64_000;

/// **Test only:** the test-only and fault-injection settings of [`EngineConfig`];
/// `rizzdb-bench` sets `work_batch` and `load_representations` for measurements. The default
/// is the production behavior.
#[cfg(feature = "testing")]
#[doc(hidden)]
#[derive(Clone)]
pub struct TestHooks {
    /// **Test only:** the recent-change table's minimum prune budget per commit (default
    /// 1 024, ADR-0019; a commit prunes up to `max(batch, 2 × the entries it records)`); tests
    /// lower it so prunes stop inside a commit's entries.
    pub conflict_prune_batch: usize,
    /// **Test only:** the batch size of every bounded operation (chunked reads, GC steps,
    /// prunes, checkpoint reads; default [`locks::WORK_BOUND`], ADR-0019); tests lower it.
    pub work_batch: usize,
    /// **Test only:** skips the insert-time uniqueness check and the reference authority's
    /// apply checks, so a test can commit a record that breaks a row-level rule (the shadow
    /// validator test).
    pub break_uniqueness: bool,
    /// **Test only:** skips automatic `UPDATE`/`DELETE` row locking so single-threaded
    /// `rizzdb_model` differential harnesses can interleave multiple open transactions on one
    /// thread without self-deadlocking.
    pub skip_dml_row_locks: bool,
    /// **Test only:** a commit writes no tombstone for the old entry of a row it updates in an
    /// ordered index (the delta keeps its new entry only), so the old entry stays visible and
    /// names a row whose tuple moved: the engine bug that the ordered reads' debug recheck
    /// catches. The reference authority's own delta check refuses such a commit in debug
    /// builds; tests use an LSM table.
    pub skip_index_tombstones: bool,
    /// **Test only:** panics inside that representation's synchronous apply of that commit,
    /// after half of its mutations were appended; the representation is disconnected and
    /// rebuilt, the commit succeeds. At a timestamp that recovery replays into a loaded
    /// representation, the replay apply panics and the representation is rebuilt instead of
    /// attached ("replay panic"). Requires `panic = "unwind"` (the workspace default): under
    /// `abort` a representation panic aborts the process and recovery rebuilds the
    /// representation.
    pub inject_rep_panic: Option<(RepId, Timestamp)>,
    /// **Test only:** panics inside the authority apply of that commit, which poisons the
    /// engine (docs/internals/mvcc-and-transactions.md: only an authority failure poisons).
    pub inject_authority_panic: Option<Timestamp>,
    /// **Test only:** distinct values one index may intern over its lifetime (default and
    /// maximum `u32::MAX − 1`); exceeding it is a failed apply, which disconnects the index
    /// (or a failed build).
    pub max_index_codes: u32,
    /// **Test only:** read-error injection for one table ([`testing::ReadFaults`]); `None`
    /// (the default) injects nothing.
    pub read_faults: Option<std::sync::Arc<testing::ReadFaults>>,
    /// **Measurement only:** load persisted indexes at recovery (default `true`). `false`
    /// treats every derived entry as `rebuild-required`: every representation is rebuilt
    /// through the handover after open.
    ///
    /// **Destructive:** when the open replays a WAL tail (or otherwise re-persists), the
    /// re-persist installs every representation as `rebuild-required` and retires its
    /// persisted file, and without a re-persist the first checkpoint after the rebuild
    /// replaces it; a later open with `true` finds no file to load until the rebuilt
    /// representations are persisted again.
    pub load_representations: bool,
    /// **Test only:** runs after each index root a facet read captures
    /// ([`testing::FacetCaptureHook`]); `None` (the default) runs nothing.
    pub facet_capture: Option<std::sync::Arc<testing::FacetCaptureHook>>,
}

#[cfg(feature = "testing")]
impl Default for TestHooks {
    fn default() -> Self {
        Self {
            conflict_prune_batch: conflict::PRUNE_BATCH,
            work_batch: locks::WORK_BOUND,
            break_uniqueness: false,
            skip_dml_row_locks: false,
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
            memory_shares: None,
            max_index_codes: DEFAULT_MAX_INDEX_CODES,
            max_index_dirty_bytes: DEFAULT_MAX_INDEX_DIRTY_BYTES,
            stream_batch_rows: 8_192,
            write_set_spill_bytes: DEFAULT_WRITE_SET_SPILL_BYTES,
            max_transaction_bytes: None,
            max_row_locks_per_transaction: DEFAULT_MAX_ROW_LOCKS_PER_TRANSACTION,
            inline_value_threshold: rizzdb_core::DEFAULT_INLINE_VALUE_THRESHOLD,
            scrub: ScrubConfig::default(),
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
            .field("memory_shares", &self.memory_shares)
            .field("max_index_codes", &self.max_index_codes)
            .field("max_index_dirty_bytes", &self.max_index_dirty_bytes)
            .field("stream_batch_rows", &self.stream_batch_rows)
            .field("write_set_spill_bytes", &self.write_set_spill_bytes)
            .field("max_transaction_bytes", &self.max_transaction_bytes)
            .field(
                "max_row_locks_per_transaction",
                &self.max_row_locks_per_transaction,
            )
            .field("inline_value_threshold", &self.inline_value_threshold)
            .field("scrub", &self.scrub);
        #[cfg(feature = "testing")]
        d.field("test", &self.test);
        d.finish()
    }
}
