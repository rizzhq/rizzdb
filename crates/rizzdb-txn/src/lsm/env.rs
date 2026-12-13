//! The per-engine environment every LSM authority of an engine shares ([`LsmEnv`]).

use rizzdb_core::{Result, Timestamp};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::files::FileKind;
use rizzdb_log::manifest::RunRef;
use rizzdb_lsm::colblock::BlockFormat;
use rizzdb_lsm::{BlockCache, RunFiles, RunHandle, Tree};

use crate::clock::Clock;
use crate::storage::{StorageCounters, StorageProgress};

use super::Handle;
#[cfg(all(test, not(loom)))]
use super::LsmConfig;

/// What every LSM authority of an engine shares: the database directory, the checkpointer's
/// retire queue (run handles retire their file when they drop), the block cache, the clock
/// seam, the backoff and run-merge settings, the storage progress generation and counters.
pub(crate) struct LsmEnv {
    pub vfs: std::sync::Arc<dyn Vfs>,
    pub retire: RetireQueue,
    pub cache: std::sync::Arc<BlockCache>,
    /// Engine-wide primary-key row cache shared across all LSM tables (`ADR-0014`).
    pub row_cache: rizzdb_base::sync::Arc<super::RowCache>,
    /// Open run files, at most `LsmConfig::max_open_runs` (ADR-0043).
    pub files: std::sync::Arc<RunFiles>,
    pub clock: std::sync::Arc<dyn Clock>,
    /// `EngineConfig::rebuild_backoff`: the first retry delay after a failed flush or
    /// compaction (doubling per consecutive failure).
    pub backoff: std::time::Duration,
    /// `EngineConfig::run_merge_policy`, for the memtables' tiered run merges.
    pub run_merge_policy: rizzdb_lsm::memtable::RunMergePolicy,
    /// Bumped by every flush, compaction and freeze install (stalled committers wait on it).
    pub progress: std::sync::Arc<StorageProgress>,
    /// Engine-wide storage counters (`LsmStats`).
    pub counters: std::sync::Arc<StorageCounters>,
    /// The WAL's appended-bytes counter (`Durable::appended_counter`) of this engine open, set
    /// once its WAL is open (an environment belongs to one open; during replay the position
    /// reads 0, and the re-persist freezes every replayed memtable anyway). Freezes, captures
    /// and installs record positions from it, and a checkpoint freezes a memtable once its table
    /// holds back half of `checkpoint_wal_bytes` (work item 9).
    pub wal: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    /// ADR-0023 decision 3 (nothing persisted may cover a timestamp above `durable_ts`): makes
    /// every commit up to a timestamp durable (`Engine::sync` of the
    /// engine that owns this environment), set once the engine starts. A memtable frozen by
    /// an apply at an `Async` commit's timestamp is flushed with that timestamp as its
    /// table's `replay_from`, so the flush first makes it durable. Unset (recovery, tests):
    /// everything is durable already.
    pub durable: std::sync::OnceLock<DurableHook>,
}

/// [`LsmEnv::durable`]: makes every commit up to a timestamp durable.
pub(crate) type DurableHook = std::sync::Arc<dyn Fn(Timestamp) -> Result<()> + Send + Sync>;

impl std::fmt::Debug for LsmEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LsmEnv")
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

impl LsmEnv {
    /// An environment with the default clock, backoff and run-merge policy (tests).
    #[cfg(all(test, not(loom)))]
    pub(crate) fn new(
        vfs: std::sync::Arc<dyn Vfs>,
        retire: RetireQueue,
        config: &LsmConfig,
    ) -> std::sync::Arc<Self> {
        Self::with_engine(
            vfs,
            retire,
            &crate::EngineConfig {
                lsm: *config,
                maintenance: crate::Maintenance::Manual,
                ..crate::EngineConfig::default()
            },
            std::sync::Arc::default(),
        )
    }

    /// The environment of an engine with `config`.
    pub(crate) fn with_engine(
        vfs: std::sync::Arc<dyn Vfs>,
        retire: RetireQueue,
        config: &crate::EngineConfig,
        counters: std::sync::Arc<StorageCounters>,
    ) -> std::sync::Arc<Self> {
        let cache = BlockCache::new(config.lsm.block_cache_bytes())
            .with_guard(rizzdb_base::locks::in_commit_section);
        let cache = if config.lsm.scan_chunks_cached() {
            cache
        } else {
            cache.without_scan_chunks()
        };
        let row_cache = rizzdb_base::sync::Arc::new(super::RowCache::new(
            config.lsm.effective_row_cache_bytes(),
        ));
        std::sync::Arc::new(Self {
            files: std::sync::Arc::new(RunFiles::new(vfs.clone(), config.lsm.max_open_runs)),
            vfs,
            retire,
            cache: std::sync::Arc::new(cache),
            row_cache,
            clock: config.clock.clone(),
            backoff: config.rebuild_backoff,
            run_merge_policy: config.run_merge_policy,
            progress: std::sync::Arc::default(),
            counters,
            wal: std::sync::OnceLock::new(),
            durable: std::sync::OnceLock::new(),
        })
    }

    /// Makes every commit up to `ts` durable before something persisted covers it
    /// ([`LsmEnv::durable`]).
    pub(crate) fn make_durable(&self, ts: Timestamp) -> Result<()> {
        self.durable.get().map_or(Ok(()), |hook| hook(ts))
    }

    /// WAL bytes appended since the engine's WAL was opened (0 before, during replay).
    pub(crate) fn wal_position(&self) -> u64 {
        self.wal
            .get()
            .map_or(0, |c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Opens a run named by a manifest or just written: cached reads through the bounded open
    /// files, retired on drop.
    pub(super) fn open_run(
        &self,
        run: &RunRef,
        tree: Tree,
        table: rizzdb_core::TableId,
        format: &BlockFormat,
    ) -> Result<Handle> {
        let retire = self.retire.clone();
        Ok(std::sync::Arc::new(
            RunHandle::open_format(&*self.vfs, run, tree, table, format)?
                .with_cache(self.cache.clone())
                .with_files(self.files.clone())
                .on_drop(std::sync::Arc::new(move |id| {
                    retire.retire(id, FileKind::Run)
                })),
        ))
    }
}
