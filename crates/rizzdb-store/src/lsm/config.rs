//! The embedder's LSM configuration: how tables store their rows ([`RowStorage`])
//! and the LSM settings ([`LsmConfig`]).

use rizzdb_core::{Error, Result};
use rizzdb_lsm::CompactionConfig;

/// How tables store their rows (`EngineConfig::row_storage`).
/// Applies to tables created from now on; a table keeps the kind its `CreateTable` record names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowStorage {
    /// New tables are LSM tables (the default).
    Lsm,
    /// **Test only:** new tables use the in-memory reference authority (the oracle). Opening a
    /// database with LSM tables (row- or column-primary) fails with `Unsupported`.
    #[cfg(feature = "testing")]
    Reference,
    /// New tables are column-primary (LSM tables with column-format runs).
    Column,
}

/// The environment variable that makes `RowStorage::Column` the default in builds with the
/// `testing` feature (the CI job `storage-column` runs the workspace suite with
/// `RIZZDB_STORAGE=column`; read only with the feature, in release builds too).
pub const STORAGE_VAR: &str = "RIZZDB_STORAGE";

impl Default for RowStorage {
    /// `Lsm`; `Column` with `RIZZDB_STORAGE=column` in a build with the `testing` feature (a
    /// build without it ignores the variable, like `RIZZDB_LSM_TINY`).
    fn default() -> Self {
        static COLUMN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let column = cfg!(feature = "testing")
            && *COLUMN.get_or_init(|| std::env::var(STORAGE_VAR).is_ok_and(|v| v == "column"));
        if column {
            RowStorage::Column
        } else {
            RowStorage::Lsm
        }
    }
}

impl RowStorage {
    /// Whether new tables are LSM tables (row- or column-primary).
    pub fn is_lsm(self) -> bool {
        matches!(self, RowStorage::Lsm | RowStorage::Column)
    }
}

/// LSM settings (`EngineConfig::lsm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LsmConfig {
    /// Total engine memory budget partitioned into fixed shares (`ADR-0088`): `1/2` read caches
    /// (`BlockCache` + `RowCache`), `1/4` write buffers (memtables, `KeyLog`, backfill), `1/8`
    /// derived index deltas, `1/8` query pool. Default 256 MiB.
    pub memory_budget: u64,
    /// Data block target size (4 KiB).
    pub block_bytes: usize,
    /// Bloom filter density (10 bits per key).
    pub bloom_bits_per_key: u32,
    /// An output run is closed at the next key once it reaches this size (8 MiB).
    pub run_target_bytes: u64,
    /// Target bytes of L1 (32 MiB).
    pub level_base_bytes: u64,
    /// Growth of the level target (10).
    pub level_ratio: u64,
    /// L0 runs that trigger an L0 compaction (4).
    pub l0_trigger: usize,
    /// L0 runs at which proportional writer slowdown starts before `l0_stop` (8; 0 disables L0
    /// slowdown; ADR-0014).
    pub l0_slowdown: usize,
    /// L0 runs that stall writes (12; item 6).
    pub l0_stop: usize,
    /// Frozen memtables that stall writes (2; a soft limit, review 13b-8).
    pub max_frozen: usize,
    /// Maximum pacing delay per commit in the slowdown stage before `WriteStalled` (2 ms;
    /// `Duration::ZERO` disables pacing sleep; ADR-0014).
    pub slowdown_max_delay: std::time::Duration,
    /// docs/internals/storage-and-wal.md: level 0 is merged into level 1 once `bytes(L0) ×
    /// l0_overlap_ratio` reaches the overlapping level-1 bytes; below that, tiered intra-L0
    /// merges, and a pair merge at `l0_stop − 2` runs. The default, 2, was set by exit 3's
    /// pre-registered selection (`rizzdb_lsm::compact::DEFAULT_L0_OVERLAP_RATIO`).
    pub l0_overlap_ratio: u64,
    /// WAL bytes after which the checkpoint task checkpoints (64 MiB). Under docs/internals/storage-and-wal.md
    /// this is also the **WAL-retention rule**, which freezes an active memtable once
    /// this much WAL was appended since its first entry, and the volume of a tree's idle
    /// interval before an idle push-down from level 0.
    pub checkpoint_wal_bytes: u64,
    /// The longest a stalled commit waits (60 s; item 6).
    pub stall_timeout: std::time::Duration,
    /// The memtable size, overriding `min(16 MiB, write_buffer / 4)`: none by default, 4 KiB
    /// in [`LsmConfig::tiny`]; tests set it with `LsmConfig::with_memtable_bytes` (the
    /// `testing` feature). Read through [`LsmConfig::memtable_bytes`]. The
    /// override's value is private, so no other production code can choose one, while a
    /// literal still takes `..Default::default()`.
    #[doc(hidden)]
    pub memtable_bytes: MemtableOverride,
    /// **Test only:** `false` disables the block cache (every block read goes to the `Vfs`,
    /// so `CheckedVfs` sees every read; agent code review of item 6). Only with the `testing`
    /// feature; read through [`LsmConfig::block_cache_enabled`].
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub block_cache: bool,
    /// **Test only:** `false`: no columnar scan leaves its chunks in the block cache, so the
    /// scan's own read and checks (docs/internals/storage-and-wal.md) run on a table of any size. Only with
    /// the `testing` feature; read through [`LsmConfig::scan_chunks_cached`].
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub scan_chunks: bool,
    /// A row group closes at this many entries at the next sequence
    /// boundary, shallow (flush, spill, level-0 outputs) then deep (rewrites into level 1 and
    /// below): `[4 096, 65 536]`; tiny `[16, 64]`.
    pub group_entries: [usize; 2],
    /// A row group closes when its estimate reaches this, shallow then deep:
    /// `[64 KiB, 2 MiB]` (docs/internals/storage-and-wal.md, amendment of 2026-12-05); tiny `[1 KiB, 4 KiB]`.
    pub group_bytes: [usize; 2],
    /// A row group closes **inside** a sequence when its entries reach this,
    /// a hard cap of at most 2^20 and at least the deep `group_entries` (2^20; tiny 128).
    pub max_group_entries: usize,
    /// A row group closes **inside** a sequence when its estimated bytes reach this,
    /// a hard cap of at most [`rizzdb_lsm::group::MAX_GROUP_BYTES`] (64 MiB) and at least the deep
    /// `group_bytes` (16 MiB; tiny 16 KiB; docs/internals/storage-and-wal.md).
    pub max_group_bytes: usize,
    /// docs/internals/storage-and-wal.md, amendment of 2026-12-04: a column run writes the row groups it closes
    /// together, column by column, in clusters of at most this many bytes, so a scan of a
    /// few columns reads a few ranges per cluster (8 MiB; tiny 16 KiB; 0: each group alone).
    /// A run being written keeps one cluster in memory.
    pub cluster_bytes: usize,
    /// An index backfill's sort buffer; a full buffer is spilled as a
    /// temporary run (4 MiB; tiny 4 KiB). Charged to `memory_budget` while active (ADR-0014).
    pub backfill_buffer_bytes: usize,
    /// ADR-0036 decision 3: a manifest file rolls to a new snapshot once its edits
    /// reach `max(manifest_roll_min, snapshot bytes)` (1 MiB; tiny 4 KiB).
    pub manifest_roll_min: u64,
    /// Engine-wide MVCC-safe primary-key row cache budget in bytes, carved out of
    /// [`Self::cache_bytes`] and capped at half of [`Self::cache_bytes`] (`32 MiB` default;
    /// `0` disables the cache, as in [`LsmConfig::tiny`] or when `block_cache` is disabled;
    /// `ADR-0014`, `ADR-0121`).
    pub row_cache_bytes: u64,
    /// docs/internals/memory-and-io.md: the most run files open at once across every LSM table of
    /// the engine (512; tiny 8); a run the bound closed is reopened by name when read again.
    pub max_open_runs: usize,
}

/// [`LsmConfig::memtable_bytes`]'s override: its value is private to this module,
/// set only by [`LsmConfig::tiny`] and, with the `testing` feature,
/// `LsmConfig::with_memtable_bytes`.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemtableOverride(Option<usize>);

/// The environment variable that makes every [`LsmConfig::default`] tiny in builds with the
/// `testing` feature (the CI job runs the whole workspace's tests with `RIZZDB_LSM_TINY=1`).
pub const LSM_TINY_VAR: &str = "RIZZDB_LSM_TINY";

/// Whether [`LSM_TINY_VAR`] is set to `1` (read once per process) in a build with the
/// `testing` feature. A build without it ignores the variable, so no measurement build runs
/// with tiny settings by accident (the feature, not `debug_assertions`, decides).
pub fn lsm_tiny() -> bool {
    static TINY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(feature = "testing")
        && *TINY.get_or_init(|| std::env::var(LSM_TINY_VAR).is_ok_and(|v| v == "1"))
}

impl Default for LsmConfig {
    /// The defaults of the spec's "Configuration"; with `RIZZDB_LSM_TINY=1` in a build with
    /// the `testing` feature the tiny settings ([`LsmConfig::tiny`]).
    fn default() -> Self {
        if lsm_tiny() {
            Self::tiny()
        } else {
            Self::standard()
        }
    }
}

impl LsmConfig {
    /// The spec's defaults (256 MiB budget, 4 KiB blocks, 8 MiB runs, L1 32 MiB, L0 trigger
    /// 4, slowdown 8, stop 12), whatever `RIZZDB_LSM_TINY` says.
    pub fn standard() -> Self {
        Self {
            memory_budget: 256 << 20,
            block_bytes: rizzdb_lsm::run::DEFAULT_BLOCK_BYTES,
            bloom_bits_per_key: rizzdb_lsm::run::DEFAULT_BLOOM_BITS_PER_KEY,
            run_target_bytes: 8 << 20,
            level_base_bytes: 32 << 20,
            level_ratio: 10,
            l0_trigger: 4,
            l0_slowdown: 8,
            l0_stop: 12,
            max_frozen: 2,
            slowdown_max_delay: std::time::Duration::from_millis(2),
            l0_overlap_ratio: rizzdb_lsm::compact::DEFAULT_L0_OVERLAP_RATIO,
            checkpoint_wal_bytes: 64 << 20,
            stall_timeout: std::time::Duration::from_secs(60),
            memtable_bytes: MemtableOverride(None),
            #[cfg(feature = "testing")]
            block_cache: true,
            #[cfg(feature = "testing")]
            scan_chunks: true,
            group_entries: rizzdb_lsm::run::DEFAULT_GROUP_ENTRIES,
            group_bytes: rizzdb_lsm::run::DEFAULT_GROUP_BYTES,
            max_group_entries: rizzdb_lsm::group::MAX_GROUP_ENTRIES,
            max_group_bytes: rizzdb_lsm::run::DEFAULT_MAX_GROUP_BYTES,
            cluster_bytes: rizzdb_lsm::run::DEFAULT_CLUSTER_BYTES,
            backfill_buffer_bytes: 4 << 20,
            manifest_roll_min: rizzdb_log::checkpoint::MANIFEST_ROLL_MIN,
            row_cache_bytes: 32 << 20,
            max_open_runs: rizzdb_lsm::DEFAULT_MAX_OPEN_RUNS,
        }
    }

    /// Settings small enough that every history freezes, flushes and compacts: memtable 4 KiB,
    /// run target 16 KiB, L0 trigger 2, 1 KiB blocks, L1 64 KiB; the rest standard.
    pub fn tiny() -> Self {
        Self {
            block_bytes: 1 << 10,
            run_target_bytes: 16 << 10,
            level_base_bytes: 64 << 10,
            l0_trigger: 2,
            memtable_bytes: MemtableOverride(Some(4 << 10)),
            group_entries: [16, 64],
            group_bytes: [1 << 10, 4 << 10],
            max_group_entries: 128,
            max_group_bytes: 16 << 10,
            cluster_bytes: 16 << 10,
            backfill_buffer_bytes: 4 << 10,
            manifest_roll_min: 4 << 10,
            row_cache_bytes: 0,
            max_open_runs: 8,
            ..Self::standard()
        }
    }

    /// Checks the group bounds: `max_group_entries` within `[deep group_entries, 2^20]`,
    /// `max_group_bytes` within `[deep group_bytes, MAX_GROUP_BYTES]`, shallow ≤ deep, every bound
    /// at least 1.
    ///
    /// # Errors
    ///
    /// `Unsupported` naming the bound.
    pub fn validate(&self) -> Result<()> {
        let [shallow, deep] = self.group_entries;
        let [shallow_bytes, deep_bytes] = self.group_bytes;
        if shallow == 0
            || shallow > deep
            || shallow_bytes == 0
            || shallow_bytes > deep_bytes
            || self.max_group_entries < deep
            || self.max_group_entries > rizzdb_lsm::group::MAX_GROUP_ENTRIES
            || self.max_group_bytes < deep_bytes
            || self.max_group_bytes > rizzdb_lsm::group::MAX_GROUP_BYTES
        {
            return Err(Error::Unsupported {
                message: format!(
                    "LSM group bounds: group_entries {:?}, group_bytes {:?}, max_group_entries {}, \
                     max_group_bytes {} (needs 1 ≤ shallow ≤ deep ≤ max_group_entries ≤ 2^20 and \
                     1 ≤ shallow_bytes ≤ deep_bytes ≤ max_group_bytes ≤ {})",
                    self.group_entries,
                    self.group_bytes,
                    self.max_group_entries,
                    self.max_group_bytes,
                    rizzdb_lsm::group::MAX_GROUP_BYTES
                ),
            });
        }
        Ok(())
    }

    /// The write buffer: every memtable of every LSM table, active and frozen (`ADR-0088`).
    pub fn write_buffer_bytes(&self) -> u64 {
        rizzdb_core::MemoryShares::from_budget(self.memory_budget).write_buffer
    }

    /// Fixed share of `memory_budget` reserved for active and frozen derived index deltas
    /// (bitmap, JSON bitmap, and full-text; `ADR-0088`).
    pub fn index_delta_bytes(&self) -> u64 {
        rizzdb_core::MemoryShares::from_budget(self.memory_budget).index_delta
    }

    /// Fixed share of `memory_budget` reserved for the SQL query pool (`ADR-0088`).
    pub fn query_pool_bytes(&self) -> u64 {
        rizzdb_core::MemoryShares::from_budget(self.memory_budget).query
    }

    /// Default fixed [`rizzdb_core::MemoryShares`] derived from this configuration (`ADR-0088`).
    pub fn memory_shares(&self) -> rizzdb_core::MemoryShares {
        let mut shares = rizzdb_core::MemoryShares::from_budget(self.memory_budget);
        if !self.block_cache_enabled() {
            shares.cache = 0;
        }
        shares
    }

    /// The memtable size at which apply freezes (`min(16 MiB, write_buffer / 4)`, at least 1
    /// KiB, or the override of [`LsmConfig::tiny`] or a test).
    pub fn memtable_bytes(&self) -> usize {
        self.memtable_bytes.0.unwrap_or_else(|| {
            let derived = (16u64 << 20)
                .min(self.write_buffer_bytes() / 4)
                .max(1 << 10);
            usize::try_from(derived).unwrap_or(usize::MAX)
        })
    }

    /// **Test only:** these settings with a memtable of `bytes` (the override
    /// [`LsmConfig::memtable_bytes`] returns).
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn with_memtable_bytes(mut self, bytes: usize) -> Self {
        self.memtable_bytes = MemtableOverride(Some(bytes));
        self
    }

    /// The WAL segment size cap with LSM tables (`max(1 MiB, memory_budget / 16)`): replay
    /// reads one segment at a time, so the cap bounds the reopen's memory (review 13b-14).
    pub fn segment_cap(&self) -> u64 {
        (1u64 << 20).max(self.memory_budget / 16)
    }

    /// Whether the block cache is on: the test-only `block_cache` field with the `testing`
    /// feature, always `true` without it.
    pub fn block_cache_enabled(&self) -> bool {
        #[cfg(feature = "testing")]
        return self.block_cache;
        #[cfg(not(feature = "testing"))]
        true
    }

    /// Whether a columnar scan may leave its chunks in the block cache: the test-only
    /// `scan_chunks` field with the `testing` feature, always `true` without it.
    pub fn scan_chunks_cached(&self) -> bool {
        #[cfg(feature = "testing")]
        return self.scan_chunks;
        #[cfg(not(feature = "testing"))]
        true
    }

    /// Dynamic idle cache ceiling of `memory_budget` (`ADR-0121`, `90%` when non-cache classes
    /// are idle, split between `BlockCache` and the shared engine-wide primary-key `RowCache`;
    /// `0` when the block cache is disabled).
    pub fn cache_bytes(&self) -> u64 {
        if !self.block_cache_enabled() {
            return 0;
        }
        rizzdb_core::default_cache_ceiling(self.memory_budget)
    }

    /// Engine-wide primary-key row cache capacity carved out of [`Self::cache_bytes`], capped at
    /// half of [`Self::cache_bytes`] so small `memory_budget` settings remain bounded even when
    /// `row_cache_bytes` stays at its default (`ADR-0014`, `ADR-0121`).
    pub fn effective_row_cache_bytes(&self) -> u64 {
        if !self.block_cache_enabled() {
            return 0;
        }
        self.row_cache_bytes.min(self.cache_bytes() / 2)
    }

    /// Block cache capacity: the remainder of [`Self::cache_bytes`] after
    /// [`Self::effective_row_cache_bytes`] (`ADR-0014`).
    pub fn block_cache_bytes(&self) -> u64 {
        self.cache_bytes()
            .saturating_sub(self.effective_row_cache_bytes())
    }

    /// Effective L0 run count at which proportional writer slowdown begins before `l0_stop`, or
    /// `None` when disabled (`l0_slowdown == 0`) or when `l0_trigger + 1 >= l0_stop` (`ADR-0014`).
    pub fn effective_l0_slowdown(&self) -> Option<usize> {
        let stop = self.l0_stop.max(1);
        if self.l0_slowdown == 0 {
            return None;
        }
        let min_slowdown = self.l0_trigger.max(1).saturating_add(1);
        if min_slowdown >= stop {
            return None;
        }
        let s = self.l0_slowdown.max(min_slowdown);
        (s < stop).then_some(s)
    }

    pub(super) fn compaction(&self) -> CompactionConfig {
        CompactionConfig {
            l0_trigger: self.l0_trigger.max(1),
            l0_stop: self.l0_stop.max(1),
            l0_overlap_ratio: self.l0_overlap_ratio.max(1),
            idle_wal_bytes: self.checkpoint_wal_bytes,
            level_base_bytes: self.level_base_bytes.max(1),
            level_ratio: self.level_ratio.max(1),
            run_target_bytes: self.run_target_bytes.max(1),
            block_bytes: self.block_bytes.max(1),
            bloom_bits_per_key: self.bloom_bits_per_key,
        }
    }
}
