//! The per-engine environment every LSM authority of an engine shares ([`LsmEnv`]).

use rizzdb_core::{Result, Timestamp};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::files::FileKind;
use rizzdb_log::manifest::RunRef;
use rizzdb_lsm::colblock::BlockFormat;
use rizzdb_lsm::{BlockCache, RunFiles, RunHandle, Tree};

use rizzdb_sync::clock::Clock;

use crate::stats::{StorageCounters, StorageProgress};

use super::Handle;
use super::LsmConfig;

/// Configuration fields needed to build an [`LsmEnv`] without depending on `EngineConfig`.
pub struct LsmEnvConfig {
    /// LSM settings.
    pub lsm: LsmConfig,
    /// Optional explicit memory share overrides (`None` derives shares from `lsm.memory_budget`).
    pub memory_shares: Option<rizzdb_core::MemoryShares>,
    /// Clock seam.
    pub clock: std::sync::Arc<dyn Clock>,
    /// First retry delay after a failed flush or compaction.
    pub backoff: std::time::Duration,
    /// Policy for tiered memtable run merges.
    pub run_merge_policy: rizzdb_lsm::memtable::RunMergePolicy,
}

/// What every LSM authority of an engine shares: the database directory, the checkpointer's
/// retire queue (run handles retire their file when they drop), the block cache, the clock
/// seam, the backoff and run-merge settings, the storage progress generation and counters.
pub struct LsmEnv {
    /// Database VFS.
    pub vfs: std::sync::Arc<dyn Vfs>,
    /// Retired file queue.
    pub retire: RetireQueue,
    /// Engine-wide unified memory manager accounting for caches, write buffers, resident metadata,
    /// txn spill buffers, query pools, and maintenance/recovery buffers.
    pub memory: std::sync::Arc<rizzdb_core::MemoryManager>,
    /// Shared LSM block cache.
    pub cache: std::sync::Arc<BlockCache>,
    /// Engine-wide primary-key row cache shared across all LSM tables (`ADR-0014`).
    pub row_cache: rizzdb_sync::sync::Arc<super::RowCache>,
    /// Configured cache ceiling (`LsmConfig::cache_bytes`).
    max_cache_bytes: u64,
    /// Configured row-cache ceiling (`LsmConfig::effective_row_cache_bytes`).
    max_row_cache_bytes: u64,
    /// Configured write-buffer share (`LsmConfig::write_buffer_bytes`).
    write_buffer_bytes: u64,
    /// Open run files, at most `LsmConfig::max_open_runs` (docs/internals/memory-and-io.md).
    pub files: std::sync::Arc<RunFiles>,
    /// Shared catalog of committed `.blb` files so durable flush installs atomically register
    /// blobs referenced by flushed L0 runs (`ADR-0089`).
    pub blobs: std::sync::Arc<crate::blobs::BlobCatalog>,
    /// Clock seam.
    pub clock: std::sync::Arc<dyn Clock>,
    /// First retry delay after a failed flush or compaction.
    pub backoff: std::time::Duration,
    /// Policy for tiered memtable run merges.
    pub run_merge_policy: rizzdb_lsm::memtable::RunMergePolicy,
    /// Bumped by every flush, compaction and freeze install (stalled committers wait on it).
    pub progress: std::sync::Arc<StorageProgress>,
    /// Engine-wide storage counters (`LsmStats`).
    pub counters: std::sync::Arc<StorageCounters>,
    /// The WAL's appended-bytes counter (`Durable::appended_counter`) of this engine open.
    pub wal: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    /// Makes every commit up to a timestamp durable before flushing an async commit's memtable.
    pub durable: std::sync::OnceLock<DurableHook>,
}

/// [`LsmEnv::durable`]: makes every commit up to a timestamp durable.
pub type DurableHook = std::sync::Arc<dyn Fn(Timestamp) -> Result<()> + Send + Sync>;

impl std::fmt::Debug for LsmEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LsmEnv")
            .field("cache", &self.cache)
            .field("memory", &self.memory)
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
        Self::with_config(
            vfs,
            retire,
            &LsmEnvConfig {
                lsm: *config,
                memory_shares: None,
                clock: std::sync::Arc::new(rizzdb_sync::clock::SystemClock::new()),
                backoff: std::time::Duration::from_millis(50),
                run_merge_policy: rizzdb_lsm::memtable::RunMergePolicy::default(),
            },
            std::sync::Arc::default(),
        )
    }

    /// The environment of an engine with `config`.
    pub fn with_config(
        vfs: std::sync::Arc<dyn Vfs>,
        retire: RetireQueue,
        config: &LsmEnvConfig,
        counters: std::sync::Arc<StorageCounters>,
    ) -> std::sync::Arc<Self> {
        let shares = config
            .memory_shares
            .unwrap_or_else(|| config.lsm.memory_shares());
        let memory = rizzdb_core::MemoryManager::with_shares(config.lsm.memory_budget, shares);
        let clock_for_mem = std::sync::Arc::clone(&config.clock);
        let clock_origin = clock_for_mem.now();
        memory.set_clock_nanos_hook(std::sync::Arc::new(move || {
            u64::try_from(
                clock_for_mem
                    .now()
                    .saturating_since(clock_origin)
                    .as_nanos(),
            )
            .unwrap_or(u64::MAX)
        }));
        counters.attach_memory(&memory);
        let max_cache_bytes = if config.lsm.block_cache_enabled() && shares.cache > 0 {
            config.lsm.cache_bytes().min(memory.dynamic_cache_ceiling())
        } else {
            0
        };
        let max_row_cache_bytes = config
            .lsm
            .effective_row_cache_bytes()
            .min(max_cache_bytes / 2);
        let write_buffer_bytes = config.lsm.write_buffer_bytes().min(shares.write_buffer);
        let cache = BlockCache::with_arbitrator(
            max_cache_bytes.saturating_sub(max_row_cache_bytes),
            std::sync::Arc::clone(memory.arbitrator()),
            memory.slot(rizzdb_core::MemoryClass::Cache),
        )
        .with_guard(rizzdb_sync::locks::in_commit_section);
        let cache = if config.lsm.scan_chunks_cached() {
            cache
        } else {
            cache.without_scan_chunks()
        };
        let row_cache = rizzdb_sync::sync::Arc::new(super::RowCache::new(
            max_row_cache_bytes,
            memory.slot(rizzdb_core::MemoryClass::Cache),
        ));
        let env = std::sync::Arc::new(Self {
            files: std::sync::Arc::new(RunFiles::new(
                vfs.clone(),
                config.lsm.max_open_runs,
                memory.clone(),
            )),
            blobs: std::sync::Arc::default(),
            vfs,
            retire,
            memory,
            cache: std::sync::Arc::new(cache),
            row_cache,
            max_cache_bytes,
            max_row_cache_bytes,
            write_buffer_bytes,
            clock: config.clock.clone(),
            backoff: config.backoff,
            run_merge_policy: config.run_merge_policy,
            progress: std::sync::Arc::default(),
            counters,
            wal: std::sync::OnceLock::new(),
            durable: std::sync::OnceLock::new(),
        });
        let weak_env = std::sync::Arc::downgrade(&env);
        env.memory.set_reclaim_hook(std::sync::Arc::new(move || {
            if rizzdb_sync::locks::in_commit_section() {
                return;
            }
            if let Some(env) = weak_env.upgrade() {
                env.reconcile_caches();
            }
        }));
        env
    }

    /// Reconciles `RowCache` and `BlockCache` effective capacities against [`Self::memory`].
    /// Must run outside `CommitSection` because shrinking caches acquires cache shard mutexes.
    pub fn reconcile_caches(&self) {
        debug_assert!(
            !rizzdb_sync::locks::in_commit_section(),
            "reconcile_caches must run outside CommitSection"
        );
        let total_cache = self
            .memory
            .cache_target(self.max_cache_bytes, self.write_buffer_bytes);
        let target_row_cache = self.max_row_cache_bytes.min(total_cache / 2);
        let target_block_cache = total_cache.saturating_sub(target_row_cache);
        self.row_cache.set_effective_capacity(target_row_cache);
        self.cache.set_effective_capacity(target_block_cache);
    }

    /// Makes every commit up to `ts` durable before something persisted covers it
    /// ([`LsmEnv::durable`]).
    pub fn make_durable(&self, ts: Timestamp) -> Result<()> {
        self.durable.get().map_or(Ok(()), |hook| hook(ts))
    }

    /// WAL bytes appended since the engine's WAL was opened (0 before, during replay).
    pub fn wal_position(&self) -> u64 {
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
