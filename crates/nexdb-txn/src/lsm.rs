//! The LSM authority (ADR 0014; Phase 13b spec, "Memtable", "Read paths", "Flush", "Leveled
//! compaction", "`LsmAuthority`", "Durability methods"): a table's rows as a row tree (`RowId →
//! row image`) and a key tree (primary key → `RowId`), each a memtable plus levels of runs
//! (`nexdb-lsm`), published together in one root per table.
//!
//! **Publication.** Readers load one [`LsmRoot`] (one root-cell clone) and read it without a
//! lock: the active memtable, the frozen memtables (newest first) and the [`Version`] of runs.
//! Every root publication takes the `install` mutex ([`LockClass::Lsm`]) and is an O(1) swap
//! built from the root current under it (the commit's apply and freeze, flush and compaction
//! installs); swapped-out roots are dropped after `install` is released (review 13b-9). Writer
//! order (Phase 11): memtable data → root → `applied` (Release) → `visible_ts`.
//!
//! **Durability.** `installed` (manifest mutex held) is the only place an installed entry
//! becomes visible in memory and the only place runs leave the **uninstalled** list: runs a
//! flush installed in memory only (a table without a manifest entry, flush step 0; recovery's
//! spills before the re-persist), which the next install names. Flush installs, durable or in
//! memory, run under the manifest mutex (lock order `flush` → manifest → `install` → root
//! cell). Flush outputs are allocated and owned by the flush, never by a checkpoint's
//! `ComponentFiles` (review of 13b item 1, finding 3).
//!
//! **Horizon.** Flushes and compactions drop versions below `H` = the authority's coverage
//! lower bound, which GC raises in `prune` only after `horizons()` excluded every pin below it
//! (so it is at most the engine's published version horizon, and the read-guard argument of
//! the spec holds unchanged); `get_by_key`'s excluded-reader rule loads the same bound after a
//! miss (decided by agent judgment (delegated 2026-11-02): the authority needs no handle on
//! the engine's atomic, and the bound never exceeds it).
//!
//! **Storage work** (item 6, `crate::storage`): the storage tasks step flushes
//! ([`LsmAuthority::flush_step`]), memtable run merges, the age and budget freezes and
//! compactions ([`LsmAuthority::compact_step`]); stalled committers help through the same
//! steps. Every flush, compaction and freeze install bumps the engine's storage progress
//! generation (the stall condvar).

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::ops::Bound;

use nexdb_column::{DeltaRoot, DeltaWriter, MemSchema};
use nexdb_core::{
    ColumnId, Error, Key, KeyRange, Result, Row, RowId, TableDef, Timestamp, Value, ValueRange,
};
#[cfg(all(test, not(loom)))]
use nexdb_log::MutationOp;
use nexdb_log::checkpoint::RetireQueue;
use nexdb_log::files::{FileId, FileKind, corrupted};
use nexdb_log::manifest::{IndexTreeState, LsmEntry, LsmTree, RunRef};
use nexdb_log::{Checkpointer, Vfs};
use nexdb_lsm::colblock::{BlockFormat, ColumnSpec};
use nexdb_lsm::key::row_key;
use nexdb_lsm::{
    BlockCache, Compaction, CompactionConfig, CompactionKind, FlushJob, FlushOutput, KeyLogRoot,
    KeyLogWriter, LEVELS, Levels, Mem, MergeCursor, Origin, Picker, RunHandle, RunOptions,
    RunValue, Tree, TreeActivity, Version, multi_point_read_projected, point_read, versions,
};

use crate::authority::{
    Applied, CheckpointTicket, ComponentEdit, ComponentFiles, RetainedBatch, RetainedValues,
    TableComponent, assert_outside_commit_section, lock_manifest, retained_cost,
};
use crate::catalog::{GcStats, PruneStep};
use crate::clock::{Clock, MonoTime};
use crate::locks::{LockClass, LockStats, WORK_BOUND, rank};
use crate::storage::{StorageCounters, StorageProgress};
use crate::sync::{AtomicBool, AtomicU64, Mutex, Ordering};
use crate::table::{
    ApplySink, ChunkedRead, DurableComponent, Fetched, Gc, Projection, RowIdRange, TableProbe,
    TableReader,
};

mod colscan;

/// Runs `f` with this thread's table-columns scans on the Phase 15 merge (tests).
pub(crate) fn with_merge_all_scan<R>(f: impl FnOnce() -> R) -> R {
    colscan::with_merge_all(f)
}
pub(crate) mod publish;
use publish::{Publisher, Sources, Tokened};

/// How tables store their rows (Phase 13b, "Configuration"; `EngineConfig::row_storage`).
/// Applies to tables created from now on; a table keeps the kind its `CreateTable` record names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowStorage {
    /// New tables are LSM tables (the P1 default, Phase 13b item 7).
    Lsm,
    /// New tables use the reference authority (the oracle). Opening a database with LSM
    /// tables (row- or column-primary) fails with `Unsupported`.
    Reference,
    /// Phase 15: new tables are column-primary (LSM tables with column-format runs).
    Column,
}

/// The environment variable that makes `RowStorage::Column` the default in debug builds
/// (Phase 15: the CI job `storage-column` runs the workspace suite with
/// `NEXDB_STORAGE=column`).
pub const STORAGE_VAR: &str = "NEXDB_STORAGE";

impl Default for RowStorage {
    /// `Lsm`; `Column` with `NEXDB_STORAGE=column` in a debug build (release builds ignore it,
    /// like `NEXDB_LSM_TINY`).
    fn default() -> Self {
        static COLUMN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let column = cfg!(debug_assertions)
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

/// LSM settings (Phase 13b, "Configuration" and "Memory budget"; `EngineConfig::lsm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LsmConfig {
    /// Memory for all LSM tables: 1/4 write buffer (memtables), 1/2 block cache, 1/4 run
    /// metadata (reported, not enforced). Default 256 MiB.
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
    /// L0 runs that stall writes (12; item 6).
    pub l0_stop: usize,
    /// Frozen memtables that stall writes (2; a soft limit, review 13b-8).
    pub max_frozen: usize,
    /// Phase 26 (ADR 0037 decision 2): level 0 is merged into level 1 once `bytes(L0) ×
    /// l0_overlap_ratio` reaches the overlapping level-1 bytes; below that, tiered intra-L0
    /// merges, and a pair merge at `l0_stop − 2` runs. The default, 2, was set by exit 3's
    /// pre-registered selection (`nexdb_lsm::compact::DEFAULT_L0_OVERLAP_RATIO`).
    pub l0_overlap_ratio: u64,
    /// WAL bytes after which the checkpoint task checkpoints (64 MiB; item 6). Phase 26 (ADR
    /// 0037 decision 1): also the **WAL-retention rule**, which freezes an active memtable once
    /// this much WAL was appended since its first entry, and the volume of a tree's idle
    /// interval before an idle push-down from level 0.
    pub checkpoint_wal_bytes: u64,
    /// The longest a stalled commit waits (60 s; item 6).
    pub stall_timeout: std::time::Duration,
    /// **Test only:** the memtable size, overriding `min(16 MiB, write_buffer / 4)`.
    #[doc(hidden)]
    pub memtable_bytes: Option<usize>,
    /// **Test only:** `false` disables the block cache (every block read goes to the `Vfs`,
    /// so `CheckedVfs` sees every read; agent code review of item 6).
    #[doc(hidden)]
    pub block_cache: bool,
    /// Phase 25a (decision 3): a row group closes at this many entries at the next sequence
    /// boundary, shallow (flush, spill, level-0 outputs) then deep (rewrites into level 1 and
    /// below): `[4 096, 65 536]`; tiny `[16, 64]`.
    pub group_entries: [usize; 2],
    /// Phase 25a: a row group closes when its estimate reaches this, shallow then deep:
    /// `[64 KiB, 512 KiB]`; tiny `[1 KiB, 4 KiB]`.
    pub group_bytes: [usize; 2],
    /// Phase 25a (R3-M5): a row group closes **inside** a sequence when its entries reach this,
    /// a hard cap of at most 2^20 and at least the deep `group_entries` (2^20; tiny 128).
    pub max_group_entries: usize,
    /// Phase 23 (decision 15): an index backfill's sort buffer; a full buffer is spilled as a
    /// temporary run (4 MiB; tiny 4 KiB). Not charged to the memtable budget.
    pub backfill_buffer_bytes: usize,
    /// Phase 26 (ADR 0036 decision 3): a manifest file rolls to a new snapshot once its edits
    /// reach `max(manifest_roll_min, snapshot bytes)` (1 MiB; tiny 4 KiB).
    pub manifest_roll_min: u64,
}

/// The environment variable that makes every [`LsmConfig::default`] tiny in debug builds
/// (Phase 13b, exit criterion 10: the CI job running the whole workspace's tests with
/// `NEXDB_LSM_TINY=1`).
pub const LSM_TINY_VAR: &str = "NEXDB_LSM_TINY";

/// Whether [`LSM_TINY_VAR`] is set to `1` (read once per process) in a debug build. Release
/// builds ignore it, so no measurement runs with tiny settings by accident (agent code review
/// of item 7; decided by agent judgment (delegated 2026-11-02)).
pub fn lsm_tiny() -> bool {
    static TINY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(debug_assertions)
        && *TINY.get_or_init(|| std::env::var(LSM_TINY_VAR).is_ok_and(|v| v == "1"))
}

impl Default for LsmConfig {
    /// The defaults of the spec's "Configuration"; with `NEXDB_LSM_TINY=1` in a debug build
    /// the tiny settings ([`LsmConfig::tiny`]).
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
    /// 4, stop 12), whatever `NEXDB_LSM_TINY` says.
    pub fn standard() -> Self {
        Self {
            memory_budget: 256 << 20,
            block_bytes: nexdb_lsm::run::DEFAULT_BLOCK_BYTES,
            bloom_bits_per_key: nexdb_lsm::run::DEFAULT_BLOOM_BITS_PER_KEY,
            run_target_bytes: 8 << 20,
            level_base_bytes: 32 << 20,
            level_ratio: 10,
            l0_trigger: 4,
            l0_stop: 12,
            max_frozen: 2,
            l0_overlap_ratio: nexdb_lsm::compact::DEFAULT_L0_OVERLAP_RATIO,
            checkpoint_wal_bytes: 64 << 20,
            stall_timeout: std::time::Duration::from_secs(60),
            memtable_bytes: None,
            block_cache: true,
            group_entries: nexdb_lsm::run::DEFAULT_GROUP_ENTRIES,
            group_bytes: nexdb_lsm::run::DEFAULT_GROUP_BYTES,
            max_group_entries: nexdb_lsm::group::MAX_GROUP_ENTRIES,
            backfill_buffer_bytes: 4 << 20,
            manifest_roll_min: nexdb_log::checkpoint::MANIFEST_ROLL_MIN,
        }
    }

    /// Settings small enough that every history freezes, flushes and compacts (Phase 13b exit
    /// criteria 1 and 10): memtable 4 KiB, run target 16 KiB, L0 trigger 2, 1 KiB blocks, L1
    /// 64 KiB; the rest standard.
    pub fn tiny() -> Self {
        Self {
            block_bytes: 1 << 10,
            run_target_bytes: 16 << 10,
            level_base_bytes: 64 << 10,
            l0_trigger: 2,
            memtable_bytes: Some(4 << 10),
            group_entries: [16, 64],
            group_bytes: [1 << 10, 4 << 10],
            max_group_entries: 128,
            backfill_buffer_bytes: 4 << 10,
            manifest_roll_min: 4 << 10,
            ..Self::standard()
        }
    }

    /// Checks the group bounds (Phase 25a, R3-M5): `max_group_entries` within
    /// `[deep group_entries, 2^20]`, shallow ≤ deep, every bound at least 1.
    ///
    /// # Errors
    ///
    /// `Unsupported` naming the bound.
    pub fn validate(&self) -> Result<()> {
        let [shallow, deep] = self.group_entries;
        if shallow == 0
            || shallow > deep
            || self.group_bytes.contains(&0)
            || self.max_group_entries < deep
            || self.max_group_entries > nexdb_lsm::group::MAX_GROUP_ENTRIES
        {
            return Err(Error::Unsupported {
                message: format!(
                    "LSM group bounds: group_entries {:?}, group_bytes {:?}, max_group_entries {} \
                     (needs 1 ≤ shallow ≤ deep ≤ max_group_entries ≤ 2^20)",
                    self.group_entries, self.group_bytes, self.max_group_entries
                ),
            });
        }
        Ok(())
    }

    /// The write buffer: every memtable of every LSM table, active and frozen.
    pub fn write_buffer_bytes(&self) -> u64 {
        self.memory_budget / 4
    }

    /// The memtable size at which apply freezes (`min(16 MiB, write_buffer / 4)`, at least 1
    /// KiB, or the test override).
    pub fn memtable_bytes(&self) -> usize {
        self.memtable_bytes.unwrap_or_else(|| {
            let derived = (16u64 << 20)
                .min(self.write_buffer_bytes() / 4)
                .max(1 << 10);
            usize::try_from(derived).unwrap_or(usize::MAX)
        })
    }

    /// The WAL segment size cap with LSM tables (`max(1 MiB, memory_budget / 16)`): replay
    /// reads one segment at a time, so the cap bounds the reopen's memory (review 13b-14).
    pub fn segment_cap(&self) -> u64 {
        (1u64 << 20).max(self.memory_budget / 16)
    }

    /// The block cache capacity (half the budget).
    pub fn cache_bytes(&self) -> u64 {
        if !self.block_cache {
            return 0;
        }
        self.memory_budget / 2
    }

    fn compaction(&self) -> CompactionConfig {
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

/// The row tree's block format of `def` (Phase 15): columns for a column-primary table.
pub(crate) fn block_format(def: &TableDef) -> BlockFormat {
    match def.storage {
        nexdb_core::TableStorage::Column => BlockFormat::Columns(
            def.columns
                .iter()
                .enumerate()
                .map(|(i, c)| ColumnSpec {
                    data_type: c.data_type,
                    // Phase 16: a dropped slot holds `Null` in rows written after the drop.
                    nullable: def
                        .accepts_null(ColumnId::new(u16::try_from(i).expect("slots fit u16"))),
                })
                .collect(),
        ),
        _ => BlockFormat::Entries,
    }
}

/// What every LSM authority of an engine shares: the database directory, the checkpointer's
/// retire queue (run handles retire their file when they drop), the block cache, the clock
/// seam, the backoff and run-merge settings, the storage progress generation and counters.
pub(crate) struct LsmEnv {
    pub vfs: std::sync::Arc<dyn Vfs>,
    pub retire: RetireQueue,
    pub cache: std::sync::Arc<BlockCache>,
    pub clock: std::sync::Arc<dyn Clock>,
    /// `EngineConfig::rebuild_backoff`: the first retry delay after a failed flush or
    /// compaction (doubling per consecutive failure).
    pub backoff: std::time::Duration,
    /// `EngineConfig::run_merge_policy`, for the memtables' tiered run merges.
    pub run_merge_policy: nexdb_column::RunMergePolicy,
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
    /// Phase 20 (ADR 0023 decision 3's rule: nothing persisted may cover a timestamp above
    /// `durable_ts`): makes every commit up to a timestamp durable (`Engine::sync` of the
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
        std::sync::Arc::new(Self {
            vfs,
            retire,
            cache: std::sync::Arc::new(
                BlockCache::new(config.lsm.cache_bytes())
                    .with_guard(crate::locks::in_commit_section),
            ),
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
    fn make_durable(&self, ts: Timestamp) -> Result<()> {
        self.durable.get().map_or(Ok(()), |hook| hook(ts))
    }

    /// WAL bytes appended since the engine's WAL was opened (0 before, during replay).
    pub(crate) fn wal_position(&self) -> u64 {
        self.wal
            .get()
            .map_or(0, |c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Opens a run named by a manifest or just written: cached reads, retired on drop.
    fn open_run(
        &self,
        run: &RunRef,
        tree: Tree,
        table: nexdb_core::TableId,
        format: &BlockFormat,
    ) -> Result<Handle> {
        let retire = self.retire.clone();
        Ok(std::sync::Arc::new(
            RunHandle::open_format(&*self.vfs, run, tree, table, format)?
                .with_cache(self.cache.clone())
                .on_drop(std::sync::Arc::new(move |id| {
                    retire.retire(id, FileKind::Run)
                })),
        ))
    }
}

type Handle = std::sync::Arc<RunHandle>;

/// The retained-bytes prefix log (Phase 13b, "Retained bytes"; ADR 0017 amendment 3).
#[derive(Debug)]
pub(crate) struct RetainedLog {
    /// `(commit_ts, cumulative superseded bytes)`, ascending, except the **gap**
    /// `[write, cursor)`: slots the current coarsening sweep emptied, which every reader skips
    /// (agent code review of item 7: draining the gap in every hold moved O(n) entries per
    /// hold; it now travels with the sweep and is drained where it is cheap).
    entries: VecDeque<(Timestamp, u64)>,
    /// `cum` of the last entry popped (or merged away at the front).
    popped_cum: u64,
    /// Coarsening starts above `cap` entries and ends at `cap / 2`.
    cap: usize,
    /// A coarsening started above `cap` and runs until `cap / 2` (and its gap is closed).
    coarsening: bool,
    /// The coarsening sweep's position: the first entry not yet considered in this sweep (the
    /// gap's end).
    cursor: usize,
    /// The gap's start: where the sweep writes the next kept entry (`write ≤ cursor`).
    write: usize,
    /// Whether the entry before `cursor` absorbed a removed one in this sweep.
    cursor_merged: bool,
    /// Entries moved by coarsening holds and gap drains (tests: the per-hold bound).
    #[cfg(test)]
    moved: usize,
}

/// The retained log's default cap (65 536 entries, ≤ 2 MiB per table).
pub(crate) const RETAINED_CAP: usize = 65_536;

impl RetainedLog {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            popped_cum: 0,
            cap: cap.max(2),
            coarsening: false,
            cursor: 0,
            write: 0,
            cursor_merged: false,
            #[cfg(test)]
            moved: 0,
        }
    }

    /// Entries, the gap excluded.
    fn live(&self) -> usize {
        self.entries.len() - (self.cursor - self.write)
    }

    fn last_cum(&self) -> u64 {
        // The newest entry is never in the gap (the sweep never considers it).
        self.entries.back().map_or(self.popped_cum, |e| e.1)
    }

    /// An update or delete at `ts` superseded `len` bytes (O(1); the commit section).
    pub(crate) fn push(&mut self, ts: Timestamp, len: u64) {
        let cum = self.last_cum() + len;
        match self.entries.back_mut() {
            Some(last) if last.0 == ts => last.1 = cum,
            _ => self.entries.push_back((ts, cum)),
        }
    }

    /// The first physical index in `lo..hi` whose entry is above `x` (binary search).
    fn above(&self, lo: usize, hi: usize, x: Timestamp) -> usize {
        let (mut lo, mut hi) = (lo, hi);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.entries[mid].0 <= x {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// `cum` of the last entry at or below `x`, else `popped_cum` (binary search on both
    /// sides of the gap).
    pub(crate) fn cum_at(&self, x: Timestamp) -> u64 {
        let after = self.above(self.cursor, self.entries.len(), x);
        if after > self.cursor {
            return self.entries[after - 1].1;
        }
        self.above(0, self.write, x)
            .checked_sub(1)
            .map_or(self.popped_cum, |i| self.entries[i].1)
    }

    /// Drains the gap if it is at the front (O(1): nothing before it moves).
    fn drain_front_gap(&mut self) {
        if self.write == 0 && self.cursor > 0 {
            self.entries.drain(..self.cursor);
            self.cursor = 0;
        }
    }

    /// Pops at most `max` entries at or below `horizon`; whether some remain.
    pub(crate) fn pop(&mut self, horizon: Timestamp, max: usize) -> bool {
        for _ in 0..max.max(1) {
            self.drain_front_gap();
            match self.entries.front() {
                Some(&(ts, cum)) if ts <= horizon => {
                    self.popped_cum = cum;
                    self.entries.pop_front();
                    if self.cursor == 0 {
                        self.cursor_merged = false;
                    }
                    self.cursor = self.cursor.saturating_sub(1);
                    self.write = self.write.saturating_sub(1);
                }
                _ => break,
            }
        }
        self.drain_front_gap();
        self.entries.front().is_some_and(|e| e.0 <= horizon)
    }

    /// Drains the gap if that moves at most `budget` entries (`VecDeque` shifts the shorter
    /// side). Returns whether the gap is empty.
    fn drain_gap_within(&mut self, budget: usize) -> bool {
        if self.write == self.cursor {
            return true;
        }
        let shifted = self.write.min(self.entries.len() - self.cursor);
        if shifted > budget {
            return false;
        }
        #[cfg(test)]
        {
            self.moved += shifted;
        }
        self.entries.drain(self.write..self.cursor);
        self.cursor = self.write;
        true
    }

    /// Above the cap: removes entries (each removed entry's bytes fold into its successor,
    /// which keeps its timestamp and `cum`), at most `max` per hold, until at most `cap / 2`
    /// remain. A sweep moves through the whole log in windows of `2 × max` entries, removing in
    /// each window the entries with the **smallest** byte deltas, never two adjacent ones nor
    /// the newest entry (review of 13b item 5: front-only merging made the oldest entry absorb
    /// ever more bytes). So one sweep at most halves the log and adds at most one removed
    /// entry's bytes to the undercount of any horizon, the smallest such deltas first; the
    /// newest entry stays exact. Across sweeps the bound compounds: an entry that absorbed a
    /// removed one may be removed by a later sweep, so a horizon's undercount can double per
    /// sweep (still bounded by the bytes between two kept entries). The kept entries of a
    /// window move down to close the gap the sweep left so far, so a hold moves at most
    /// `2 × max` entries and a sweep O(n) (agent code review of item 7); the gap is drained
    /// once that moves at most `2 × max` entries (at the latest at the sweep's end, where only
    /// the newest entries follow it). Returns the entries removed.
    pub(crate) fn coarsen(&mut self, max: usize) -> usize {
        let window_len = 2 * max.max(1);
        if self.live() > self.cap {
            self.coarsening = true;
        }
        if !self.coarsening {
            return 0;
        }
        if self.live() <= self.cap / 2 {
            // Done removing: close the gap (bounded moves per hold), then stop.
            if !self.drain_gap_within(window_len) {
                let end = (self.cursor + window_len).min(self.entries.len());
                for i in self.cursor..end {
                    self.entries[self.write] = self.entries[i];
                    self.write += 1;
                }
                #[cfg(test)]
                {
                    self.moved += end - self.cursor;
                }
                self.cursor = end;
                if !self.drain_gap_within(window_len) {
                    return 0;
                }
            }
            self.coarsening = false;
            return 0;
        }
        let n = self.entries.len();
        if self.cursor + 1 >= n {
            // Next sweep: the gap is followed by at most the newest entry (O(1) to drain).
            self.drain_gap_within(usize::MAX);
            self.cursor = 0;
            self.write = 0;
            self.cursor_merged = false;
        }
        let n = self.entries.len();
        let start = self.cursor;
        let end = (start + window_len).min(n - 1); // the newest entry is never removed
        let mut prev = self
            .write
            .checked_sub(1)
            .map_or(self.popped_cum, |i| self.entries[i].1);
        let deltas: Vec<u64> = (start..end)
            .map(|i| {
                let c = self.entries[i].1;
                let d = c - prev;
                prev = c;
                d
            })
            .collect();
        let mut order: Vec<usize> = (0..deltas.len()).collect();
        order.sort_by_key(|&j| (deltas[j], j));
        let limit = (self.live() - self.cap / 2)
            .min(max.max(1))
            .min(deltas.len().div_ceil(2));
        let mut removed = vec![false; deltas.len()];
        let mut count = 0;
        for j in order {
            if count == limit {
                break;
            }
            // Never next to a removed entry (the successor of a removed one absorbed it).
            let left = if j == 0 {
                self.cursor_merged
            } else {
                removed[j - 1]
            };
            let right = removed.get(j + 1).copied().unwrap_or(false);
            if left || right {
                continue;
            }
            removed[j] = true;
            count += 1;
        }
        // The kept entries move down to the gap's start (`write ≤ start`: in order, never
        // overwriting an unread entry); the gap grows by the removed ones.
        for (j, &gone) in removed.iter().enumerate() {
            if !gone {
                self.entries[self.write] = self.entries[start + j];
                self.write += 1;
                #[cfg(test)]
                {
                    self.moved += 1;
                }
            }
        }
        self.cursor_merged = removed.last().copied().unwrap_or(false);
        self.cursor = end;
        self.drain_gap_within(window_len);
        count
    }

    /// Whether a coarsening is under way (`prune` reports more work until it ends).
    pub(crate) fn coarsening(&self) -> bool {
        self.coarsening
    }

    #[cfg(all(test, not(loom)))]
    pub(crate) fn len(&self) -> usize {
        self.live()
    }

    /// The entries, the gap excluded (tests).
    #[cfg(all(test, not(loom)))]
    pub(crate) fn kept(&self) -> Vec<(Timestamp, u64)> {
        let (a, b) = (self.write, self.cursor);
        self.entries
            .iter()
            .enumerate()
            .filter(|(i, _)| *i < a || *i >= b)
            .map(|(_, e)| *e)
            .collect()
    }
}

/// The active memtable's writers (commit section only): the row tree's delta log and one key
/// log per key-form tree, the key tree first (Phase 23 item 6a: the table's trees are a list).
struct MemWriter {
    rows: DeltaWriter,
    logs: Vec<(Tree, KeyLogWriter)>,
    first_ts: Option<Timestamp>,
    /// The WAL append counter when the oldest entry was applied (the WAL-retention rule; ADR
    /// 0037 decision 1).
    first_wal: Option<u64>,
}

impl MemWriter {
    /// Whether no tree holds an entry.
    fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.logs.iter().all(|(_, l)| l.is_empty())
    }

    /// The key tree's log (the first key log).
    fn keys(&mut self) -> &mut KeyLogWriter {
        &mut self.logs[0].1
    }

    /// The trees of the memtable, in list order.
    fn trees(&self) -> Vec<Tree> {
        std::iter::once(Tree::Rows)
            .chain(self.logs.iter().map(|(t, _)| *t))
            .collect()
    }
}

/// A published memtable of every tree.
#[derive(Clone)]
pub(crate) struct MemRoot {
    rows: DeltaRoot,
    /// One key log per key-form tree, in the writer's order (the key tree first).
    logs: Vec<(Tree, KeyLogRoot)>,
    /// Heap bytes (`heap_bytes` of every tree).
    bytes: usize,
    /// The oldest entry's timestamp.
    first_ts: Option<Timestamp>,
    /// The WAL append counter when the oldest entry was applied (the WAL-retention rule).
    first_wal: Option<u64>,
}

impl MemRoot {
    #[cfg(all(test, not(loom)))]
    fn is_empty(&self) -> bool {
        self.rows.version_count() == 0 && self.logs.iter().all(|(_, l)| l.is_empty())
    }

    /// The key log of `tree`, if this memtable has one.
    fn log(&self, tree: Tree) -> Option<&KeyLogRoot> {
        self.logs.iter().find(|(t, _)| *t == tree).map(|(_, l)| l)
    }

    /// The key tree's log.
    fn keys(&self) -> &KeyLogRoot {
        &self.logs[0].1
    }

    /// Whether `tree`'s part of the memtable holds an entry.
    fn has_entries(&self, tree: Tree) -> bool {
        match tree {
            Tree::Rows => self.rows.version_count() > 0,
            _ => self.log(tree).is_some_and(|l| !l.is_empty()),
        }
    }
}

/// A frozen memtable: immutable, flushed oldest first.
pub(crate) struct Frozen {
    mem: MemRoot,
    /// Phase 16: the schema current at the freeze (every row of the memtable is at or below
    /// its definition); the flush writes with it.
    schema: std::sync::Arc<SchemaSnapshot>,
    /// Every commit of the table at or below it is in this or an older memtable.
    freeze_ts: Timestamp,
    /// The table's next row sequence at `freeze_ts` (committed rows).
    next_sequence: u64,
    /// Live bytes at `freeze_ts`.
    live_bytes: u64,
    /// [`LsmEnv::wal_position`] at the freeze: the table's WAL position once this memtable's
    /// flush is installed (work item 9).
    freeze_wal: u64,
    /// The flush's identity check at install.
    token: u64,
}

impl Tokened for Frozen {
    fn token(&self) -> u64 {
        self.token
    }
}

/// What a reader loads: the active memtable, the frozen ones (newest first), the `Version`
/// and the number of uninstalled flushes (their runs are in the version; `begin_checkpoint`'s
/// dirty rule).
pub(crate) type LsmRoot = Sources<MemRoot, Frozen, Version>;

impl Sources<MemRoot, Frozen, Version> {
    fn row_mems(&self) -> Vec<Mem<'_>> {
        std::iter::once(Mem::Rows(&self.mem.rows))
            .chain(self.frozen.iter().map(|f| Mem::Rows(&f.mem.rows)))
            .collect()
    }

    fn key_mems(&self) -> Vec<Mem<'_>> {
        self.log_mems(Tree::Keys)
    }

    /// The memtables of key-form tree `tree`, newest first (a memtable without the tree is
    /// skipped).
    fn log_mems(&self, tree: Tree) -> Vec<Mem<'_>> {
        std::iter::once(&self.mem)
            .chain(self.frozen.iter().map(|f| &f.mem))
            .filter_map(|m| m.log(tree).map(Mem::Keys))
            .collect()
    }
}

/// A flush installed in memory only (flush step 0, a replay spill): its runs are in the
/// `Version` and named by the table's next install.
#[derive(Clone, Debug)]
struct Uninstalled {
    freeze_ts: Timestamp,
    /// The flush's runs, one per tree that had entries.
    runs: Vec<(Tree, RunRef)>,
}

impl Uninstalled {
    /// The run of `tree`, if the flush wrote one.
    fn run(&self, tree: Tree) -> Option<&RunRef> {
        self.runs.iter().find(|(t, _)| *t == tree).map(|(_, r)| r)
    }
}

/// Durability state, changed only under the manifest mutex (`component`, `uninstalled`) or by
/// the capture (`capture`, commit section). A rank-7 mutex held O(1) or O(uninstalled).
#[derive(Debug, Default)]
struct Durability {
    component: Option<LsmEntry>,
    /// Oldest first.
    uninstalled: Vec<Uninstalled>,
    /// The last capture.
    capture: Option<Capture>,
}

/// What `begin_checkpoint` recorded for its ticket.
#[derive(Clone, Copy, Debug)]
struct Capture {
    token: u64,
    /// The checkpoint timestamp `C`.
    ts: Timestamp,
    /// Live bytes at `C`.
    live: u64,
    /// [`LsmEnv::wal_position`] at the capture (the entry's WAL position once raised to `C`).
    wal: u64,
}

/// The in-progress flush (behind the `flush` mutex; review 13b-10): whoever holds the mutex
/// continues it.
#[derive(Debug, Default)]
struct FlushState {
    job: Option<(u64, FlushJob)>,
    /// Consecutive failed attempts: the storage task and helpers back off
    /// (`backoff × 2^(k−1)`).
    failures: u32,
    /// The storage task retries no earlier (clock seam), nor does a stalled committer's help
    /// (`EngineInner::admit_storage`).
    retry_at: MonoTime,
}

/// One tree's compaction state (behind its mutex; review 13b-2.5).
#[derive(Debug, Default)]
struct CompactionState {
    picker: Picker,
    job: Option<Compaction>,
    /// Phase 26 (ADR 0037 rule 4): the WAL append counter at this tree's last idle push-down
    /// from level 0 (0, the open's start, before the first): the cost limit's mark. In memory.
    idle_push_at: u64,
    /// Consecutive failed attempts (not `StorageCorrupted`, which stops the tree).
    failures: u32,
    retry_at: MonoTime,
}

/// The idle marks of a table's trees (ADR 0037 rule 4; behind `LsmAuthority::flush_marks`).
#[derive(Debug, Default)]
struct IdleMarks {
    /// Per tree, the WAL append counter at its last run-writing flush install (absent: 0).
    flushed: std::collections::HashMap<Tree, u64>,
    /// Phase 26 (26a/4 follow-up, spec note 70): the trees an explicit
    /// `Engine::checkpoint_flushing` marked idle. Such a tree counts as idle without the
    /// volume interval and the cost limit until its next run-writing flush, its next write
    /// (the traffic flag, seen by its next pick) or its next idle push-down from level 0,
    /// which consumes the mark: one bypass per explicit checkpoint.
    explicit: HashSet<Tree>,
}

/// `backoff × 2^(failures − 1)` after `now`.
pub(crate) fn retry_after(now: MonoTime, backoff: std::time::Duration, failures: u32) -> MonoTime {
    let factor = 1u32 << failures.saturating_sub(1).min(16);
    now.saturating_add(backoff.saturating_mul(factor))
}

/// What one flush step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlushStep {
    /// No frozen memtable (or, for a task step, the flush backs off or another holder runs it).
    Nothing,
    /// One bounded step of the oldest frozen memtable's flush.
    Stepped,
    /// The flush finished and installed (durably or in memory).
    Installed,
}

/// What one compaction step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompactStep {
    /// Nothing to compact (or waiting: no entry, uninstalled runs, backoff, corrupt tree, or
    /// another holder runs it).
    Nothing,
    /// One bounded step.
    Stepped,
    /// The compaction finished: installed (`true`), or stale and retired.
    Finished(bool),
}

/// What the storage rules read of one table (one root load; `LsmAuthority::storage_view`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct StorageView {
    /// Frozen memtables.
    pub frozen: usize,
    /// Heap bytes of the active memtable.
    pub active_bytes: usize,
    /// Heap bytes of the active and frozen memtables.
    pub memtable_bytes: usize,
    /// The WAL append counter when the active memtable's oldest entry was applied (the
    /// WAL-retention rule; ADR 0037 decision 1; `Durable::appended_counter`).
    pub active_wal_from: Option<u64>,
    /// The first tree in list order whose level 0 holds at least `l0_stop` runs.
    pub l0_full: Option<Tree>,
    /// Whether compactions can run (an entry and no uninstalled runs).
    pub compactable: bool,
    /// Flushes installed in memory only.
    pub uninstalled: usize,
    /// Whether the table has a manifest entry.
    pub has_entry: bool,
    /// Whether a tree's compaction met corrupt data.
    pub corrupt: bool,
    /// Phase 16: the current definition is newer than the durable system file (flush installs
    /// stay in memory until a checkpoint).
    pub schema_pending: bool,
}

/// A computed memtable run merge (outside every lock), installed in the commit section.
pub(crate) struct MemMerge {
    rows: Option<nexdb_column::MergedRun>,
    logs: Vec<(Tree, nexdb_lsm::keylog::MergedKeyRun)>,
}

/// Counters of an LSM authority (tests and measurements).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LsmStatus {
    /// Frozen memtables.
    pub frozen: usize,
    /// Flushes installed in memory only, not yet named by a manifest.
    pub uninstalled: usize,
    /// Runs per level of the row tree.
    pub row_runs: [usize; LEVELS],
    /// Runs per level of the key tree.
    pub key_runs: [usize; LEVELS],
    /// Whether the table has a manifest entry.
    pub has_entry: bool,
    /// The timestamp of the active memtable's oldest entry.
    pub active_since: Option<Timestamp>,
    /// Flushes completed (in memory or durable).
    pub flushes: u64,
    /// Compactions installed.
    pub compactions: u64,
    /// Replay spills skipped because the pre-replay lease was used up.
    pub spills_skipped: u64,
    /// Heap bytes of the active memtable.
    pub active_bytes: usize,
    /// Heap bytes of the active and frozen memtables.
    pub memtable_bytes: usize,
    /// Trees whose compaction met corrupt data and stopped (`[rows, keys]`).
    pub corrupt: [bool; 2],
    /// Run metadata pinned by the published `Version` (index, filter and properties of every
    /// run; the memory budget's quarter, Phase 13b "Memory budget").
    pub metadata_bytes: usize,
    /// Bytes of the run files the published `Version` names (every tree).
    pub run_bytes: u64,
    /// Phase 23: the table's ordered-index trees.
    pub index_trees: usize,
    /// Phase 23: runs of every ordered-index tree.
    pub index_runs: usize,
    /// Phase 23: ordered-index trees whose compaction met corrupt data.
    pub corrupt_index_trees: usize,
    /// Of `run_bytes`, the row tree's (Phase 15: column against row format on disk).
    pub row_run_bytes: u64,
    /// Phase 24 (measurement): data blocks of the row tree's runs, entries or column blocks
    /// (the block cache's unit; `row_run_bytes / row_blocks` is the average block's file
    /// bytes, metadata included).
    pub row_blocks: usize,
    /// Phase 26 (item 26a/0): level 0's run file bytes, row tree and key tree.
    pub level0_bytes: [u64; 2],
}

/// Test hook run inside `installed` between the `Version` build and the root swap.
pub(crate) type InstallHook = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Phase 16: one definition of an LSM table with what its storage derives from it.
#[derive(Debug)]
pub(crate) struct SchemaSnapshot {
    /// The definition.
    pub(crate) def: TableDef,
    /// The row tree's block format: entries for an LSM table, columns for a column-primary
    /// table (Phase 15), one spec per slot, dropped slots nullable.
    pub(crate) format: BlockFormat,
    /// The definition's column types: what a memtable generation's `DeltaWriter` is built
    /// over.
    pub(crate) mem_schema: std::sync::Arc<MemSchema>,
    /// The commit timestamp of the DDL that produced it (0 for the definition at creation or
    /// open, durable by construction).
    pub(crate) changed_at: Timestamp,
}

impl SchemaSnapshot {
    fn new(def: &TableDef, changed_at: Timestamp) -> Self {
        let types: Vec<_> = def.columns.iter().map(|c| c.data_type).collect();
        Self {
            def: def.clone(),
            format: block_format(def),
            mem_schema: std::sync::Arc::new(MemSchema::new(&types)),
            changed_at,
        }
    }

    /// The definition's slot count (a run's `schema_columns`).
    pub(crate) fn slot_count(&self) -> u32 {
        u32::try_from(self.def.columns.len()).unwrap_or(u32::MAX)
    }
}

/// The LSM authority of one table.
pub(crate) struct LsmAuthority {
    /// The definition at creation or open: its id, name and primary key never change; the
    /// current slots are in `schema` (Phase 16).
    def: TableDef,
    /// Phase 16: the current schema snapshot (definition, row-tree format, memtable types);
    /// replaced by `schema_changed`, captured once by each job and by each frozen memtable.
    schema: std::sync::Mutex<std::sync::Arc<SchemaSnapshot>>,
    /// Phase 16: the capture timestamp of the newest installed checkpoint (its system file
    /// holds the catalog through it): a schema snapshot whose `changed_at` is at most this is
    /// durable ("Durability of a schema change").
    durable_through: AtomicU64,
    /// Phase 16: the current schema's `changed_at` (what `storage_view` compares with
    /// `durable_through` without the schema mutex; code review of items 2b and 3, finding 8).
    schema_changed_at: AtomicU64,
    config: LsmConfig,
    env: std::sync::Arc<LsmEnv>,
    locks: std::sync::Arc<LockStats>,
    /// Keys per root load in `scan_key_range` (`TestHooks::work_batch`).
    batch: usize,
    chunk_entries: usize,
    /// Allocator of `RowId` sequences.
    next_sequence: AtomicU64,
    /// One above the largest committed sequence (the durable meta's value).
    committed_next: AtomicU64,
    applied: AtomicU64,
    lower: AtomicU64,
    live_bytes: AtomicU64,
    publisher: Publisher<MemRoot, Frozen, Version>,
    writer: Mutex<MemWriter>,
    retained: Mutex<RetainedLog>,
    durability: std::sync::Mutex<Durability>,
    flush: std::sync::Mutex<FlushState>,
    /// Per tree, its compaction state (created at the tree's first compaction step; the
    /// registry mutex is held O(trees) to find or add one).
    compaction: std::sync::Mutex<
        std::collections::BTreeMap<Tree, std::sync::Arc<std::sync::Mutex<CompactionState>>>,
    >,
    next_token: AtomicU64,
    /// The WAL position ([`LsmEnv::wal_position`]) at which the installed entry's
    /// `replay_from` was set: the WAL this table holds back starts there (work item 9). Raised
    /// by durable flush installs (the frozen memtable's `freeze_wal`) and by checkpoint
    /// installs that raise `replay_from` to their `C` (the capture's position).
    replay_wal: AtomicU64,
    /// Durable flush installs are allowed (after recovery's re-persist, or at creation).
    storage: AtomicBool,
    flushes: AtomicU64,
    compactions: AtomicU64,
    spills_skipped: AtomicU64,
    install_hook: std::sync::Mutex<Option<InstallHook>>,
    /// Test hook run by a flush after its job finished, before its install takes the
    /// manifest mutex.
    flush_hook: std::sync::Mutex<Option<InstallHook>>,
    /// Per tree, the `StorageCorrupted` error its compaction met (review 13b-11): the tree's
    /// compaction stops and commits to the table fail fast in `admit_write`.
    corrupt: std::sync::Mutex<std::collections::BTreeMap<Tree, Error>>,
    /// Phase 23 (ADR 0029 decision 1): the table's ordered indexes attached to its storage,
    /// with their build state (every install lists them; a leaf mutex held O(indexes)).
    index_states: std::sync::Mutex<std::collections::BTreeMap<nexdb_core::IndexId, IndexTreeState>>,
    /// Phase 23 item 7b (ADR 0030 decision 4): the indexes whose completion flag is set
    /// (in the commit section; a leaf mutex, O(log indexes) per unique probe and validation).
    complete: std::sync::Mutex<std::collections::BTreeSet<nexdb_core::IndexId>>,
    any_corrupt: AtomicBool,
    /// Phase 26 (ADR 0037 rule 4): per tree, the WAL append counter at its last run-writing
    /// flush install (absent: 0, the open's start); with the traffic flag, the idle mark. A
    /// write into a memtable needs no mark of its own: while its entry is in a memtable the
    /// traffic flag is set, and the flush that takes it out sets a later mark. In memory, so
    /// it resets at open. A leaf mutex.
    flush_marks: std::sync::Mutex<IdleMarks>,
    /// The table's storage task panicked (agent code review of item 6): stalled committers
    /// help as if there were no executor.
    task_dead: AtomicBool,
}

impl std::fmt::Debug for LsmAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LsmAuthority")
            .field("table", &self.def.id)
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

/// The tree `tree` of `entry` (an empty tree if the entry has none).
fn entry_tree(entry: &LsmEntry, tree: Tree) -> LsmTree {
    entry
        .tree(tree.kind())
        .cloned()
        .unwrap_or(LsmTree { levels: Vec::new() })
}

fn row_id(sequence: u64) -> RowId {
    RowId::new(sequence)
}

fn std_lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A key-range bound as key-tree bytes: the key tree's keys are `Key` bytes (ADR 0025), so a
/// range of encoded keys is a range of tree keys as it is.
fn bound_key(b: Bound<&Key>) -> Bound<&[u8]> {
    match b {
        Bound::Included(k) => Bound::Included(k.as_bytes()),
        Bound::Excluded(k) => Bound::Excluded(k.as_bytes()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

impl LsmAuthority {
    fn build(
        def: TableDef,
        created_at: Timestamp,
        config: &LsmConfig,
        env: std::sync::Arc<LsmEnv>,
        locks: std::sync::Arc<LockStats>,
        version: Version,
        component: Option<LsmEntry>,
    ) -> Self {
        let schema = std::sync::Arc::new(SchemaSnapshot::new(&def, Timestamp::ZERO));
        let durable_through = def
            .evolution
            .dropped
            .values()
            .map(|ts| ts.get())
            .max()
            .unwrap_or(0);
        let mem_schema = schema.mem_schema.clone();
        // Chunks scale with the memtable: a tiny test memtable is not frozen by one chunk's
        // slots, a large one copies few chunk pointers per new chunk.
        let chunk_entries = (config.memtable_bytes() / 4_096).clamp(16, WORK_BOUND);
        let (next_sequence, replay_from, live) =
            component.as_ref().map_or((0, created_at, 0), |e| {
                (e.next_sequence, e.replay_from, e.live_bytes)
            });
        let index_states = component
            .as_ref()
            .map(|e| e.index_states().into_iter().collect())
            .unwrap_or_default();
        let writer = MemWriter {
            rows: DeltaWriter::new(mem_schema.clone(), 0, chunk_entries, chunk_entries),
            logs: version
                .trees()
                .iter()
                .map(Levels::tree)
                .filter(|t| t.is_key_form())
                .map(|t| (t, KeyLogWriter::new(chunk_entries, chunk_entries)))
                .collect(),
            first_ts: None,
            first_wal: None,
        };
        let mem = MemRoot {
            bytes: 0,
            ..Self::mem_root(&writer)
        };
        let root = LsmRoot {
            mem,
            frozen: std::sync::Arc::new([]),
            version: std::sync::Arc::new(version),
            uninstalled: 0,
        };
        Self {
            def,
            schema: std::sync::Mutex::new(schema),
            // The definition a table opens with is the catalog's at `checkpoint_ts`: its drops
            // are in a durable system file (code review of items 2b and 3, finding 3).
            durable_through: AtomicU64::new(durable_through),
            schema_changed_at: AtomicU64::new(0),
            config: *config,
            env,
            locks,
            batch: WORK_BOUND,
            chunk_entries,
            next_sequence: AtomicU64::new(next_sequence),
            committed_next: AtomicU64::new(next_sequence),
            applied: AtomicU64::new(replay_from.get()),
            lower: AtomicU64::new(replay_from.get()),
            live_bytes: AtomicU64::new(live),
            publisher: Publisher::new(root),
            writer: Mutex::new(writer),
            retained: Mutex::new(RetainedLog::new(RETAINED_CAP)),
            durability: std::sync::Mutex::new(Durability {
                component,
                ..Durability::default()
            }),
            flush: std::sync::Mutex::new(FlushState::default()),
            compaction: std::sync::Mutex::default(),
            next_token: AtomicU64::new(1),
            replay_wal: AtomicU64::new(0),
            storage: AtomicBool::new(false),
            flushes: AtomicU64::new(0),
            compactions: AtomicU64::new(0),
            spills_skipped: AtomicU64::new(0),
            install_hook: std::sync::Mutex::new(None),
            flush_hook: std::sync::Mutex::new(None),
            corrupt: std::sync::Mutex::default(),
            index_states: std::sync::Mutex::new(index_states),
            complete: std::sync::Mutex::default(),
            any_corrupt: AtomicBool::new(false),
            flush_marks: std::sync::Mutex::default(),
            task_dead: AtomicBool::new(false),
        }
    }

    /// An empty table created at `created_at` (no manifest entry: `needs_write`); coverage
    /// `[created_at, created_at]`.
    pub(crate) fn new(
        def: TableDef,
        created_at: Timestamp,
        next_sequence: u64,
        config: &LsmConfig,
        env: std::sync::Arc<LsmEnv>,
        locks: std::sync::Arc<LockStats>,
    ) -> Self {
        let id = def.id;
        let a = Self::build(
            def,
            created_at,
            config,
            env,
            locks,
            Version::empty(id),
            None,
        );
        a.next_sequence.store(next_sequence, Ordering::Relaxed);
        a.committed_next.store(next_sequence, Ordering::Relaxed);
        a
    }

    /// Recovery (Phase 13b, "Open"): every run of `entry` opened (`RunHandle::open_format` with
    /// the table's block format, Phase 15: the manifest checks and C1), a `Version` from the levels (shape checked), empty memtables, coverage
    /// `[replay_from, replay_from]`, `next_sequence` and live bytes from the entry.
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` naming the run and the check; `Io` for a missing run.
    pub(crate) fn open(
        def: TableDef,
        created_at: Timestamp,
        entry: &LsmEntry,
        config: &LsmConfig,
        env: std::sync::Arc<LsmEnv>,
        locks: std::sync::Arc<LockStats>,
    ) -> Result<Self> {
        let id = def.id;
        let format = block_format(&def);
        let open = |kind| {
            let tree = Tree::of_kind(kind);
            Levels::from_tree(tree, id, &entry_tree(entry, tree), |r| {
                env.open_run(r, tree, id, &format)
            })
        };
        let version = Version::from_trees(
            entry
                .trees()
                .map(|(kind, _)| open(kind))
                .collect::<Result<_>>()?,
        );
        Ok(Self::build(
            def,
            created_at,
            config,
            env.clone(),
            locks,
            version,
            Some(entry.clone()),
        ))
    }

    /// Keys walked per root load in `scan_key_range` (tests lower it).
    pub(crate) fn with_batch(mut self, batch: usize) -> Self {
        self.batch = batch.max(1);
        self
    }

    /// **Tests:** the retained log's cap.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn with_retained_cap(self, cap: usize) -> Self {
        *crate::sync::lock(&self.retained) = RetainedLog::new(cap);
        self
    }

    /// After recovery's re-persist (or at creation): flush installs of a table with an entry
    /// are durable from now on. Before it (replay spills, the re-persist's own flushes) every
    /// flush is installed in memory and named by the re-persist (no manifest mid-replay).
    pub(crate) fn start_storage(&self) {
        self.storage.store(true, Ordering::Release);
    }

    /// **Test only:** a hook run inside `installed` between the `Version` build and the swap.
    pub(crate) fn set_install_hook(&self, hook: Option<InstallHook>) {
        *std_lock(&self.install_hook) = hook;
    }

    /// **Test only:** a hook run by a flush between its job's end and its install.
    pub(crate) fn set_flush_hook(&self, hook: Option<InstallHook>) {
        *std_lock(&self.flush_hook) = hook;
    }

    fn load(&self) -> crate::sync::Arc<LsmRoot> {
        self.publisher.load(&self.locks)
    }

    /// The current schema snapshot (Phase 16).
    pub(crate) fn schema(&self) -> std::sync::Arc<SchemaSnapshot> {
        std_lock(&self.schema).clone()
    }

    /// Whether `schema`'s definition is in a durable checkpoint's system file.
    fn durable(&self, schema: &SchemaSnapshot) -> bool {
        schema.changed_at.get() <= self.durable_through.load(Ordering::Acquire)
    }

    /// The run options of a flush, spill or backfill: the shallow group bounds (compactions
    /// pick theirs by output level, [`Self::group_bounds`]).
    fn tuning_options(&self, origin: Origin, format: &BlockFormat) -> RunOptions {
        let [shallow, _] = self.group_bounds();
        RunOptions {
            block_bytes: self.config.block_bytes.max(1),
            bloom_bits_per_key: self.config.bloom_bits_per_key,
            origin,
            format: format.clone(),
            group_entries: shallow.group_entries,
            group_bytes: shallow.group_bytes,
            max_group_entries: shallow.max_group_entries,
        }
    }

    /// Phase 25a (decision 3): the shallow and the deep group bounds.
    fn group_bounds(&self) -> [nexdb_lsm::group::GroupBounds; 2] {
        let c = &self.config;
        std::array::from_fn(|k| nexdb_lsm::group::GroupBounds {
            group_entries: c.group_entries[k].max(1),
            group_bytes: c.group_bytes[k].max(1),
            max_group_entries: c.max_group_entries,
        })
    }

    /// A compaction of `plan` with this table's settings: row-tree outputs in its block
    /// format (Phase 15).
    fn compaction(&self, plan: nexdb_lsm::CompactionPlan, config: &CompactionConfig) -> Compaction {
        // One source of the block settings: the flush's options (code review of item 2a).
        // Phase 16: the current schema's format (outputs hold at most their inputs' slots),
        // and the data removal of dropped columns: a slot whose drop is durable and at or
        // below the plan's horizon (no reader's snapshot predates it) is written `Null`.
        let schema = self.schema();
        let o = self.tuning_options(Origin::Compaction, &schema.format);
        let durable = self.durable_through.load(Ordering::Acquire);
        let nulled = if plan.tree == Tree::Rows {
            schema
                .def
                .evolution
                .dropped
                .iter()
                .filter(|(_, ts)| **ts <= plan.horizon && ts.get() <= durable)
                .map(|(c, _)| c.index())
                .collect()
        } else {
            Vec::new()
        };
        Compaction::new(plan, config)
            .with_format(o.format, self.group_bounds())
            .with_nulled(nulled)
    }

    /// Empty writers of `trees` (the row tree and the key-form trees, in list order).
    fn fresh_writer(&self, trees: &[Tree]) -> MemWriter {
        MemWriter {
            rows: DeltaWriter::new(
                self.schema().mem_schema.clone(),
                0,
                self.chunk_entries,
                self.chunk_entries,
            ),
            logs: trees
                .iter()
                .filter(|t| t.is_key_form())
                .map(|t| {
                    (
                        *t,
                        KeyLogWriter::new(self.chunk_entries, self.chunk_entries),
                    )
                })
                .collect(),
            first_ts: None,
            first_wal: None,
        }
    }

    fn mem_root(w: &MemWriter) -> MemRoot {
        let rows = w.rows.root();
        let logs: Vec<(Tree, KeyLogRoot)> = w.logs.iter().map(|(t, l)| (*t, l.root())).collect();
        let bytes = rows.heap_bytes() + logs.iter().map(|(_, l)| l.heap_bytes()).sum::<usize>();
        MemRoot {
            rows,
            logs,
            bytes,
            first_ts: w.first_ts,
            first_wal: w.first_wal,
        }
    }

    /// The compaction state of `tree` (added at its first use).
    fn compaction_state(&self, tree: Tree) -> std::sync::Arc<std::sync::Mutex<CompactionState>> {
        std_lock(&self.compaction).entry(tree).or_default().clone()
    }

    /// The table's trees in list order (the published `Version`'s).
    pub(crate) fn trees(&self) -> Vec<Tree> {
        self.load()
            .version
            .trees()
            .iter()
            .map(Levels::tree)
            .collect()
    }

    /// Phase 23: the attached ordered indexes and their tree states, by id.
    fn index_list(&self) -> Vec<(nexdb_core::IndexId, IndexTreeState)> {
        std_lock(&self.index_states)
            .iter()
            .map(|(i, s)| (*i, *s))
            .collect()
    }

    /// Phase 23: whether `tree` is an index tree in `Building` (ADR 0030 decision 3).
    fn index_building(&self, tree: Tree) -> bool {
        match tree {
            Tree::Index(i) => {
                std_lock(&self.index_states).get(&i) == Some(&IndexTreeState::Building)
            }
            Tree::Rows | Tree::Keys => false,
        }
    }

    /// Phase 23 (ADR 0030 decision 3): writes `entries` (sorted, distinct keys, each with its
    /// owner) of index `index` as runs of entries at `t0`: one temporary run (`split = false`,
    /// a spill), or runs closed at `run_target_bytes` (the tree's last level). The files are
    /// synced, and the directory too. Every file created is in `files` (retired by the caller
    /// on an error, or once merged).
    ///
    /// # Errors
    ///
    /// `Io` from the writes or the id allocation.
    pub(crate) fn backfill_write(
        &self,
        index: nexdb_core::IndexId,
        t0: Timestamp,
        entries: &mut dyn Iterator<Item = Result<(Box<[u8]>, u64)>>,
        split: bool,
        manifest: &std::sync::Mutex<Checkpointer>,
        files: &mut Vec<FileId>,
    ) -> Result<Vec<RunRef>> {
        let tree = Tree::Index(index);
        let schema = self.schema();
        let options = self.tuning_options(Origin::Backfill, &BlockFormat::Entries);
        let target = self.config.compaction().run_target_bytes.max(1);
        let mut out = Vec::new();
        let mut writer: Option<nexdb_lsm::RunWriter> = None;
        for e in entries {
            let (key, owner) = e?;
            if writer.is_none() {
                let id = Self::allocate(manifest)?;
                files.push(id);
                writer = Some(nexdb_lsm::RunWriter::new(
                    &*self.env.vfs,
                    id,
                    tree,
                    self.def.id,
                    schema.slot_count(),
                    options.clone(),
                )?);
            }
            let w = writer.as_mut().expect("created above");
            w.push(&key, t0, Some(&owner.to_le_bytes()))?;
            if split && w.bytes() >= target {
                out.push(writer.take().expect("open").finish()?);
            }
        }
        if let Some(w) = writer {
            out.push(w.finish()?);
        }
        if !out.is_empty() {
            self.env.vfs.sync_dir()?;
        }
        Ok(out)
    }

    /// Phase 23: the entries of temporary backfill runs `spills` of index `index`, merged in
    /// key order (one block resident per run).
    ///
    /// # Errors
    ///
    /// A run's open or block read errors.
    pub(crate) fn backfill_merge(
        &self,
        index: nexdb_core::IndexId,
        spills: &[RunRef],
    ) -> Result<crate::table::BackfillEntries> {
        let tree = Tree::Index(index);
        // Without the environment's retire hook: the builder retires the temporary runs once.
        let handles = spills
            .iter()
            .map(|r| {
                nexdb_lsm::RunHandle::open_format(
                    &*self.env.vfs,
                    r,
                    tree,
                    self.def.id,
                    &BlockFormat::Entries,
                )
                .map(std::sync::Arc::new)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut cursor = MergeCursor::over_runs(&handles, &[])?;
        Ok(Box::new(std::iter::from_fn(move || {
            let e = cursor.entry()?;
            let item = match e.value() {
                Some(RunValue::Owner(o)) => Ok((Box::<[u8]>::from(e.key), *o)),
                _ => Err(Error::StorageCorrupted {
                    file: "backfill".to_owned(),
                    offset: 0,
                    reason: "a backfill entry without its owner".to_owned(),
                }),
            };
            if let Err(err) = cursor.advance() {
                return Some(Err(err));
            }
            Some(item)
        })))
    }

    /// Phase 23 (ADR 0030 decision 3, build step 4): installs index `index`'s backfill `runs`
    /// as its tree's last level and its state `Backfilled`, in one manifest edit. `Ok(false)`
    /// (nothing changed) while the table has no entry, its `replay_from` is below `t0` (the
    /// runs' timestamp; a flush or checkpoint raises it) or the tree is not in the entry yet.
    ///
    /// # Errors
    ///
    /// A run's open, or the install's errors.
    pub(crate) fn install_backfill(
        &self,
        index: nexdb_core::IndexId,
        t0: Timestamp,
        runs: &[RunRef],
        manifest: &std::sync::Mutex<Checkpointer>,
    ) -> Result<bool> {
        let tree = Tree::Index(index);
        let ready = |m: &Checkpointer| {
            matches!(
                m.current().tables.get(&self.def.id),
                Some(TableComponent::Lsm(e)) if e.replay_from >= t0 && e.index_state(index).is_some()
            )
        };
        // Checked before the runs are opened: a dropped handle of an uninstalled run retires
        // (deletes) its file. Once true it stays true (`replay_from` only rises, and the
        // entry lists the tree from then on).
        if !ready(&lock_manifest(manifest).0) {
            return Ok(false);
        }
        // On an error every run is retired here, once: an opened one by its handle's drop, the
        // others explicitly (as `install_flush`; review of 6b/7a, 5).
        let mut handles = Vec::new();
        for r in runs {
            match self
                .env
                .open_run(r, tree, self.def.id, &BlockFormat::Entries)
            {
                Ok(h) => handles.push(h),
                Err(e) => {
                    let opened: HashSet<FileId> = handles.iter().map(|h| h.id()).collect();
                    self.retire(
                        runs.iter()
                            .map(|r| r.file.id)
                            .filter(|f| !opened.contains(f)),
                    );
                    return Err(e);
                }
            }
        }
        let (mut m, _rank) = lock_manifest(manifest);
        debug_assert!(ready(&m), "an install's preconditions stay true");
        // Review of 8, 7b, 9 (M1): an index dropped since the build began installs nothing;
        // the runs' handles drop here and retire them. (A drop after this check leaves the
        // tree in the entry until the next edit, whose exact list removes it; the version
        // below keeps only attached trees.)
        if !std_lock(&self.index_states).contains_key(&index) {
            drop(m);
            drop(handles);
            return Err(Error::UnknownIndex { index });
        }
        let edit = ComponentEdit::InstallBackfill {
            index,
            runs: runs.to_vec(),
        };
        let entry = self.install_edit(&mut m, &edit)?;
        if let Some(st) = std_lock(&self.index_states).get_mut(&index) {
            *st = IndexTreeState::Backfilled;
        }
        self.installed_locked(&entry, &handles, None);
        drop(m);
        Ok(true)
    }

    /// Phase 23: retires backfill files (temporary runs, or outputs of a failed attempt).
    pub(crate) fn retire_files(&self, ids: &[FileId]) {
        self.retire(ids.iter().copied());
    }

    /// Phase 23: the attached ordered indexes' trees, by id.
    fn index_trees(&self) -> Vec<Tree> {
        std_lock(&self.index_states)
            .keys()
            .map(|i| Tree::Index(*i))
            .collect()
    }

    /// Level-0 runs of `tree` in the published root (0 for a tree the table lacks).
    pub(crate) fn level0_runs(&self, tree: Tree) -> usize {
        self.load()
            .version
            .get(tree)
            .map_or(0, |l| l.level(0).len())
    }

    /// Publishes a root with `mem` as the active memtable and `frozen` pushed in front of the
    /// current frozen list (`install` held for O(frozen) work; the old root dropped after).
    fn publish_mem(&self, mem: MemRoot, frozen: Option<std::sync::Arc<Frozen>>) {
        let froze = frozen.is_some();
        let added = mem.bytes + frozen.as_ref().map_or(0, |f| f.mem.bytes);
        let old = self.publisher.publish_mem(&self.locks, mem, frozen);
        self.env.counters.memtable_delta(added, old.mem.bytes);
        drop(old);
        if froze {
            self.env.progress.bump();
        }
    }

    /// Freezes the writer's memtable at `freeze_ts` (writer held; commit section): empty
    /// writers replace it, and a root with the frozen memtable in front is published.
    fn freeze_locked(&self, w: &mut MemWriter, freeze_ts: Timestamp) {
        let mem = Self::mem_root(w);
        *w = self.fresh_writer(&w.trees());
        let frozen = std::sync::Arc::new(Frozen {
            mem,
            schema: self.schema(),
            freeze_ts,
            next_sequence: self.committed_next.load(Ordering::Relaxed),
            live_bytes: self.live_bytes.load(Ordering::Relaxed),
            freeze_wal: self.env.wal_position(),
            token: self.next_token.fetch_add(1, Ordering::Relaxed),
        });
        self.publish_mem(Self::mem_root(w), Some(frozen));
    }

    /// A drained commit-section step (the caller holds the commit mutex): freezes the active
    /// memtable at `at` (the section's `visible_ts`, at or above `applied`; Phase 21 P7) if it
    /// is non-empty. Returns whether it froze.
    pub(crate) fn freeze_at(&self, at: Timestamp) -> bool {
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        if w.is_empty() {
            return false;
        }
        debug_assert!(
            self.applied.load(Ordering::Relaxed) <= at.get(),
            "a freeze point at or above the last applied commit"
        );
        self.freeze_locked(&mut w, at);
        true
    }

    /// **Tests:** [`LsmAuthority::freeze_at`] the last applied commit.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn freeze(&self) -> bool {
        self.freeze_at(Timestamp::new(self.applied.load(Ordering::Relaxed)))
    }

    /// Phase 25 (item A0; spec exits 3, 4 and 9, finding M5): the row tree's groups by their
    /// entries, `out[k]` counting those with `2^k ≤ entries < 2^(k + 1)`, over every run of
    /// the published root. Before run format 2 a group is one block: a column block's
    /// entries come from its header (the cache's bytes or the file, never inserting), an
    /// entries block's from a read that bypasses the cache. Measurement only: it reads every
    /// block of the tree.
    pub(crate) fn group_histogram(&self) -> Result<Vec<u64>> {
        let root = self.load();
        let mut out = vec![0u64; 21];
        for l in 0..LEVELS {
            for run in root.version.rows().level(l) {
                for b in 0..run.block_count() {
                    let entries = match run.format() {
                        nexdb_lsm::colblock::BlockFormat::Columns(_) => run.read_raw(b)?.entries(),
                        nexdb_lsm::colblock::BlockFormat::Entries => run.read_block(b)?.len(),
                    };
                    let k = (usize::BITS - 1 - entries.max(1).leading_zeros()) as usize;
                    out[k.min(20)] += 1;
                }
            }
        }
        Ok(out)
    }

    /// Counters.
    pub(crate) fn status(&self) -> LsmStatus {
        let root = self.load();
        let mut row_runs = [0; LEVELS];
        let mut key_runs = [0; LEVELS];
        for (l, n) in row_runs.iter_mut().enumerate() {
            *n = root.version.rows().level(l).len();
        }
        for (l, n) in key_runs.iter_mut().enumerate() {
            *n = root.version.keys().level(l).len();
        }
        let (corrupt, corrupt_index_trees) = {
            let c = std_lock(&self.corrupt);
            (
                Tree::PRIMARY.map(|t| c.contains_key(&t)),
                c.keys().filter(|t| matches!(t, Tree::Index(_))).count(),
            )
        };
        let index_levels = root.version.index_trees();
        LsmStatus {
            frozen: root.frozen.len(),
            uninstalled: root.uninstalled,
            row_runs,
            key_runs,
            has_entry: std_lock(&self.durability).component.is_some(),
            active_since: root.mem.first_ts,
            flushes: self.flushes.load(Ordering::Relaxed),
            compactions: self.compactions.load(Ordering::Relaxed),
            spills_skipped: self.spills_skipped.load(Ordering::Relaxed),
            active_bytes: root.mem.bytes,
            memtable_bytes: Self::memtables_of(&root),
            corrupt,
            metadata_bytes: root.version.metadata_bytes(),
            run_bytes: root
                .version
                .trees()
                .iter()
                .flat_map(|levels| (0..LEVELS).map(|l| levels.level_bytes(l)))
                .sum(),
            row_run_bytes: (0..LEVELS)
                .map(|l| root.version.rows().level_bytes(l))
                .sum(),
            row_blocks: root
                .version
                .rows()
                .runs()
                .map(|(_, h)| h.block_count())
                .sum(),
            index_trees: index_levels.len(),
            index_runs: index_levels.iter().map(Levels::run_count).sum(),
            corrupt_index_trees,
            level0_bytes: [
                root.version.rows().level_bytes(0),
                root.version.keys().level_bytes(0),
            ],
        }
    }

    fn memtables_of(root: &LsmRoot) -> usize {
        root.mem.bytes + root.frozen.iter().map(|f| f.mem.bytes).sum::<usize>()
    }

    /// The table's id.
    pub(crate) fn table(&self) -> nexdb_core::TableId {
        self.def.id
    }

    /// The configuration the authority was built with.
    pub(crate) fn config(&self) -> &LsmConfig {
        &self.config
    }

    /// What the storage rules read from the published root (one root load).
    pub(crate) fn storage_view(&self) -> StorageView {
        let root = self.load();
        let compactable = root.uninstalled == 0 && std_lock(&self.durability).component.is_some();
        StorageView {
            frozen: root.frozen.len(),
            active_bytes: root.mem.bytes,
            memtable_bytes: Self::memtables_of(&root),
            active_wal_from: root.mem.first_wal,
            l0_full: root
                .version
                .trees()
                .iter()
                .find(|t| t.level(0).len() >= self.config.l0_stop.max(1))
                .map(Levels::tree),
            compactable,
            uninstalled: root.uninstalled,
            has_entry: std_lock(&self.durability).component.is_some(),
            corrupt: self.any_corrupt.load(Ordering::Acquire),
            schema_pending: self.schema_changed_at.load(Ordering::Acquire)
                > self.durable_through.load(Ordering::Acquire),
        }
    }

    /// The first `StorageCorrupted` error a compaction of this table met, if any.
    pub(crate) fn corruption(&self) -> Option<Error> {
        if !self.any_corrupt.load(Ordering::Acquire) {
            return None;
        }
        std_lock(&self.corrupt).values().next().cloned()
    }

    /// Marks the table's storage task dead (it panicked): committers help from now on.
    pub(crate) fn mark_task_dead(&self) {
        self.task_dead.store(true, Ordering::Release);
    }

    /// Whether the table's storage task panicked.
    pub(crate) fn task_dead(&self) -> bool {
        self.task_dead.load(Ordering::Acquire)
    }

    /// Whether storage work may run (after recovery's re-persist; review 13b-3.2).
    pub(crate) fn storage_started(&self) -> bool {
        self.storage.load(Ordering::Acquire)
    }

    /// The `FileId`s of the runs the published root names (tests).
    pub(crate) fn run_ids(&self) -> BTreeSet<FileId> {
        let root = self.load();
        root.version
            .trees()
            .iter()
            .flat_map(Levels::runs)
            .map(|(_, h)| h.id())
            .collect()
    }

    fn allocate(manifest: &std::sync::Mutex<Checkpointer>) -> Result<FileId> {
        let (mut m, _rank) = lock_manifest(manifest);
        m.allocate()
    }

    /// Flushes the oldest frozen memtable to completion and installs it (step 4 if the table
    /// has an entry and storage runs, else in memory, step 0). Returns whether there was one.
    ///
    /// # Errors
    ///
    /// The flush's I/O errors and install errors; the outputs are retired and the memtable
    /// stays frozen (step 5).
    pub(crate) fn flush_oldest(&self, manifest: &std::sync::Mutex<Checkpointer>) -> Result<bool> {
        let _rank = crate::locks::ranked(rank::MAINTENANCE);
        let mut state = std_lock(&self.flush);
        self.flush_locked(&mut state, manifest)
    }

    /// One step of the oldest frozen memtable's flush (storage step 1, Phase 13b "Storage
    /// tasks"): at most one block written, or the install once the job is done. A **task**
    /// step (`task`) skips the flush while another holder has the `flush` mutex (it continues
    /// the same shared flush) or while a failed flush backs off (`backoff × 2^(k−1)`, clock
    /// seam); a helper's step waits for the mutex and ignores the backoff (its error goes to
    /// the committer).
    ///
    /// # Errors
    ///
    /// The flush's I/O and install errors (outputs retired, memtable still frozen).
    pub(crate) fn flush_step(
        &self,
        manifest: &std::sync::Mutex<Checkpointer>,
        task: bool,
    ) -> Result<FlushStep> {
        let _rank = crate::locks::ranked(rank::MAINTENANCE);
        let mut state = if task {
            match self.flush.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return Ok(FlushStep::Nothing),
            }
        } else {
            std_lock(&self.flush)
        };
        if task && state.failures > 0 && self.env.clock.now() < state.retry_at {
            return Ok(FlushStep::Nothing);
        }
        self.flush_step_locked(&mut state, manifest)
    }

    /// When the failed flush may be retried (clock seam), or `None` after a success.
    pub(crate) fn flush_retry_at(&self) -> Option<MonoTime> {
        let _rank = crate::locks::ranked(rank::MAINTENANCE);
        let state = std_lock(&self.flush);
        (state.failures > 0).then_some(state.retry_at)
    }

    /// When `tree`'s failed compaction may be retried (clock seam), or `None` after a success.
    pub(crate) fn compaction_retry_at(&self, tree: Tree) -> Option<MonoTime> {
        let _rank = crate::locks::ranked(rank::MAINTENANCE);
        let slot = self.compaction_state(tree);
        let state = std_lock(&slot);
        (state.failures > 0).then_some(state.retry_at)
    }

    /// Replay (Phase 13b, "Replay"): spills every frozen memtable to runs installed in memory
    /// (named by the re-persist), if `allowed` (the pre-replay lease has ids left); else the
    /// memtables stay frozen and the skip is counted.
    pub(crate) fn spill(
        &self,
        manifest: &std::sync::Mutex<Checkpointer>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<()> {
        // The lease is checked before every flush (review of 13b item 5): a spill never
        // extends the lease mid-replay.
        while !self.load().frozen.is_empty() {
            if !allowed() {
                self.spills_skipped.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            self.flush_oldest(manifest)?;
        }
        Ok(())
    }

    fn retire(&self, ids: impl IntoIterator<Item = FileId>) {
        self.env
            .retire
            .retire_all(ids.into_iter().map(|id| (id, FileKind::Run)));
    }

    /// Drives the oldest frozen memtable's flush to its install (`flush` mutex held).
    fn flush_locked(
        &self,
        state: &mut FlushState,
        manifest: &std::sync::Mutex<Checkpointer>,
    ) -> Result<bool> {
        loop {
            match self.flush_step_locked(state, manifest)? {
                FlushStep::Nothing => return Ok(false),
                FlushStep::Stepped => {}
                FlushStep::Installed => return Ok(true),
            }
        }
    }

    /// Counts a failed flush attempt (step 5) and sets its backoff.
    fn flush_failed(&self, state: &mut FlushState) {
        state.failures = state.failures.saturating_add(1);
        state.retry_at = retry_after(self.env.clock.now(), self.env.backoff, state.failures);
        self.env
            .counters
            .flush_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    /// One step of the shared in-progress flush of the oldest frozen memtable (`flush` mutex
    /// held; review 13b-10): continue it, or start it, or install it once done.
    fn flush_step_locked(
        &self,
        state: &mut FlushState,
        manifest: &std::sync::Mutex<Checkpointer>,
    ) -> Result<FlushStep> {
        let root = self.load();
        let Some(f) = root.frozen.last().cloned() else {
            return Ok(FlushStep::Nothing);
        };
        drop(root);
        if state.job.as_ref().is_some_and(|(t, _)| *t != f.token) {
            // Engine bug: the in-progress flush is not of the oldest frozen memtable.
            debug_assert!(false, "engine bug: a flush of a memtable no longer frozen");
            if let Some((_, job)) = state.job.take() {
                self.retire(job.files().iter().copied());
            }
        }
        if state.job.is_none() {
            let origin = if self.storage.load(Ordering::Acquire) {
                // Phase 20: the install raises `replay_from` to `freeze_ts`, which an apply
                // freeze may have taken at a not yet durable `Async` commit.
                if let Err(e) = self.env.make_durable(f.freeze_ts) {
                    self.flush_failed(state);
                    return Err(e);
                }
                Origin::Flush
            } else {
                Origin::Spill
            };
            let h = Timestamp::new(self.lower.load(Ordering::Acquire));
            // Phase 16: the memtable's own schema (a later `ADD` does not reach its rows).
            // Phase 23 item 8: a dropped index's log in a frozen memtable is not flushed.
            let attached = self.index_trees();
            let logs: Vec<(Tree, &KeyLogRoot)> = f
                .mem
                .logs
                .iter()
                .filter(|(t, _)| !matches!(t, Tree::Index(_)) || attached.contains(t))
                .map(|(t, l)| (*t, l))
                .collect();
            let job = FlushJob::of_trees(
                self.def.id,
                f.schema.slot_count(),
                &f.mem.rows,
                &logs,
                f.freeze_ts,
                h,
                self.tuning_options(origin, &f.schema.format),
            );
            state.job = Some((f.token, job));
        }
        let (_, job) = state.job.as_mut().expect("set above");
        if !job.is_done() {
            if let Err(e) = job.step(&*self.env.vfs, &mut || Self::allocate(manifest)) {
                let (_, job) = state.job.take().expect("in progress");
                self.retire(job.files().iter().copied());
                self.flush_failed(state);
                return Err(e);
            }
            if !job.is_done() {
                return Ok(FlushStep::Stepped);
            }
        }
        let (_, job) = state.job.take().expect("done");
        let files = job.files().to_vec();
        let out = job.finish();
        let hook = std_lock(&self.flush_hook).clone();
        if let Some(hook) = hook {
            hook();
        }
        let written = out.stats.bytes_written;
        let row_bytes = out.run(Tree::Rows).map_or(0, |r| r.file.len);
        match self.install_flush(manifest, &f, out, &files) {
            Ok(()) => {
                state.failures = 0;
                self.flushes.fetch_add(1, Ordering::Relaxed);
                self.env.counters.flushes.fetch_add(1, Ordering::Relaxed);
                self.env
                    .counters
                    .flush_bytes
                    .fetch_add(written, Ordering::Relaxed);
                self.env
                    .counters
                    .row_tree_bytes
                    .fetch_add(row_bytes, Ordering::Relaxed);
                Ok(FlushStep::Installed)
            }
            Err(e) => {
                self.flush_failed(state);
                Err(e)
            }
        }
    }

    /// Storage step 2: the next tiered run merge of the active memtable's row and key logs,
    /// computed from the published root outside every lock (`None`: nothing to merge).
    pub(crate) fn memtable_merge(&self) -> Option<MemMerge> {
        let root = self.load();
        let policy = self.env.run_merge_policy;
        let rows = root.mem.rows.merge_runs(policy);
        let logs: Vec<(Tree, nexdb_lsm::keylog::MergedKeyRun)> = root
            .mem
            .logs
            .iter()
            .filter_map(|(t, l)| Some((*t, l.merge_runs(policy)?)))
            .collect();
        (rows.is_some() || !logs.is_empty()).then_some(MemMerge { rows, logs })
    }

    /// Installs `merged` into the active memtable's writers and publishes the root (the
    /// caller holds the commit section, maintenance priority; O(runs)). A merge of a memtable
    /// frozen meanwhile does not install. Returns whether one did.
    pub(crate) fn install_memtable_merge(&self, merged: MemMerge) -> bool {
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        let mut installed = false;
        if let Some(m) = merged.rows {
            installed |= w.rows.install_merged_run(m);
        }
        for (tree, m) in merged.logs {
            if let Some((_, log)) = w.logs.iter_mut().find(|(t, _)| *t == tree) {
                installed |= log.install_merged_run(m);
            }
        }
        if installed {
            let mem = Self::mem_root(&w);
            self.publish_mem(mem, None);
            self.env.counters.run_merges.fetch_add(1, Ordering::Relaxed);
        }
        installed
    }

    /// Step 4 (durable) or step 0 (in memory) under the manifest mutex. On an error the outputs
    /// are retired (their handles' drop, or explicitly before they were opened).
    fn install_flush(
        &self,
        manifest: &std::sync::Mutex<Checkpointer>,
        f: &Frozen,
        mut out: FlushOutput,
        files: &[FileId],
    ) -> Result<()> {
        let id = self.def.id;
        // Phase 23 item 8: the run of an index dropped during the flush is not installed.
        // (A drop under the manifest mutex below is ordered after this by the edit's list.)
        let attached = self.index_trees();
        let (keep, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut out.runs)
            .into_iter()
            .partition(|(t, _)| !matches!(t, Tree::Index(_)) || attached.contains(t));
        out.runs = keep;
        self.retire(gone.iter().map(|(_, r)| r.file.id));
        let files: Vec<FileId> = files
            .iter()
            .copied()
            .filter(|f| gone.iter().all(|(_, r)| r.file.id != *f))
            .collect();
        let files = &files[..];
        // ADR 0037 rule 4: the trees this flush writes a run into are not idle from here on
        // (marked before the install: a failed install is retried as a new flush).
        self.mark_flushed(&out.runs);
        let mut handles = Vec::new();
        for (tree, run) in &out.runs {
            match self.env.open_run(run, *tree, id, &self.schema().format) {
                Ok(h) => handles.push(h),
                Err(e) => {
                    let opened: HashSet<FileId> = handles.iter().map(|h| h.id()).collect();
                    self.retire(files.iter().copied().filter(|f| !opened.contains(f)));
                    return Err(e);
                }
            }
        }
        let (mut m, _rank) = lock_manifest(manifest);
        let root = self.load();
        if root.frozen.last().map(|o| o.token) != Some(f.token) {
            debug_assert!(
                false,
                "engine bug: the flushed memtable is not the oldest frozen"
            );
            return Err(Error::Unsupported {
                message: format!(
                    "table {}: flush of a memtable no longer frozen",
                    self.def.name
                ),
            });
        }
        drop(root);
        let mut d = std_lock(&self.durability);
        // Phase 16 ("Durability of a schema change"): a memtable whose schema is newer than the
        // durable system file installs in memory only; the next checkpoint names it.
        if d.component.is_some() && self.storage.load(Ordering::Acquire) && self.durable(&f.schema)
        {
            // Step 4: name the uninstalled runs (oldest first), then this flush's outputs.
            let indexes = self.index_list();
            let listed = |t: &Tree| match t {
                Tree::Index(i) => indexes.iter().any(|(x, _)| x == i),
                Tree::Rows | Tree::Keys => true,
            };
            let runs = d
                .uninstalled
                .iter()
                .flat_map(|u| u.runs.iter())
                .chain(&out.runs)
                .filter(|(t, _)| listed(t))
                .map(|(t, r)| (t.kind(), r.clone()))
                .collect();
            drop(d);
            let edit = ComponentEdit::AddL0Runs {
                indexes,
                runs,
                ts: f.freeze_ts,
                next_sequence: f.next_sequence,
                live_bytes: f.live_bytes,
            };
            let entry = self.install_edit(&mut m, &edit)?;
            self.replay_wal.fetch_max(f.freeze_wal, Ordering::Relaxed);
            self.installed_locked(&entry, &handles, Some(f.token));
        } else {
            // Step 0: in memory only; the runs join the `Version` in front of level 0.
            d.uninstalled.push(Uninstalled {
                freeze_ts: f.freeze_ts,
                runs: out.runs.clone(),
            });
            let uninstalled = d.uninstalled.len();
            drop(d);
            let cur = self.load();
            let mut trees = Vec::new();
            for levels in cur.version.trees() {
                let tree = levels.tree();
                let mut runs: Vec<Vec<Handle>> =
                    (0..LEVELS).map(|l| levels.level(l).to_vec()).collect();
                runs[0].splice(0..0, handles.iter().filter(|h| h.tree() == tree).cloned());
                trees.push(
                    Levels::new(tree, id, runs).expect("engine bug: a flush breaks L0 order"),
                );
            }
            self.swap_version(Version::from_trees(trees), Some(f.token), uninstalled);
        }
        drop(m);
        Ok(())
    }

    /// Installs `edit` of this table's entry (manifest mutex held; Phase 26: one edit
    /// appended to the manifest, O(entry), no clone of the manifest); returns the installed
    /// entry. The runs it stopped referencing are retired when their handles drop, not from
    /// the outcome: an older `Version` may still read them.
    fn install_edit(&self, m: &mut Checkpointer, edit: &ComponentEdit) -> Result<LsmEntry> {
        let id = self.def.id;
        m.install_edit(&nexdb_log::manifest::ManifestEdit::new(vec![
            nexdb_log::manifest::EditOp::Table {
                table: id,
                edit: edit.clone(),
            },
        ]))?;
        match &m.current().tables[&id] {
            TableComponent::Lsm(e) => Ok(e.clone()),
            TableComponent::FullState(_) => unreachable!("an LSM edit yields an LSM entry"),
        }
    }

    /// Publishes `version` (built under the manifest mutex) with the frozen memtable `token`
    /// removed: O(frozen) under `install`, the old root dropped after it; then bumps the
    /// storage progress generation (stalled committers re-check).
    fn swap_version(&self, version: Version, remove: Option<u64>, uninstalled: usize) {
        // Phase 23: an index tree added (`index_added`) after `version` was built is kept.
        // Phase 23 item 8: and only attached index trees (a drop meanwhile removes one).
        let old = self.publisher.swap_version_with(
            &self.locks,
            |cur| {
                let attached = std_lock(&self.index_states);
                version.with_trees_of(cur).retain_trees(|t| match t {
                    Tree::Index(i) => attached.contains_key(&i),
                    Tree::Rows | Tree::Keys => true,
                })
            },
            remove,
            uninstalled,
        );
        let removed = remove.map_or(0, |t| {
            old.frozen
                .iter()
                .filter(|f| f.token == t)
                .map(|f| f.mem.bytes)
                .sum()
        });
        self.env.counters.memtable_delta(0, removed);
        drop(old);
        self.env.progress.bump();
    }

    /// `installed` (manifest mutex held): adopt `entry`, drop the runs it names from the
    /// uninstalled list, build the `Version` from the entry plus the runs still uninstalled (in
    /// front of level 0) outside `install`, remove the frozen memtable `remove` of a step-4
    /// flush, swap in O(1).
    fn installed_locked(&self, entry: &LsmEntry, fresh: &[Handle], remove: Option<u64>) {
        let named: HashSet<FileId> = entry.runs().map(|r| r.file.id).collect();
        // Everything here runs under the manifest mutex, which every change of `uninstalled`
        // and `component` holds (flush step 0 included), so the list read now is the list
        // adopted after the swap's build; the test hook below sits in that window.
        // Phase 23 item 8: a dropped index's run is never named; it does not keep a flush
        // uninstalled.
        let attached_now = self.index_trees();
        let still = |u: &Uninstalled| {
            u.runs.iter().any(|(t, r)| {
                (!matches!(t, Tree::Index(_)) || attached_now.contains(t))
                    && !named.contains(&r.file.id)
            })
        };
        let uninstalled: Vec<Uninstalled> = std_lock(&self.durability)
            .uninstalled
            .iter()
            .filter(|u| still(u))
            .cloned()
            .collect();
        let cur = self.load();
        let id = self.def.id;
        let build = |tree: Tree| {
            let mut t = entry_tree(entry, tree);
            if t.levels.is_empty() {
                t.levels.push(Vec::new());
            }
            let extra = uninstalled
                .iter()
                .rev()
                .filter_map(|u| u.run(tree).cloned());
            t.levels[0].splice(0..0, extra);
            Levels::from_tree(tree, id, &t, |r| {
                if let Some(h) = cur.version.find(r.file.id) {
                    return Ok(h.clone());
                }
                if let Some(h) = fresh.iter().find(|h| h.id() == r.file.id) {
                    return Ok(h.clone());
                }
                // Every run an install names was opened before it (no I/O under the manifest
                // mutex; review of 13b item 5).
                debug_assert!(false, "engine bug: run {} installed unopened", r.file.id.0);
                Err(corrupted(
                    &format!("run {}", r.file.id.0),
                    "installed without an open handle",
                ))
            })
            .expect("engine bug: an installed LSM entry does not open")
        };
        // Phase 23: the entry's trees and the attached index trees it does not list yet (an
        // index added after the edit was made; its runs, if any, are uninstalled).
        // An entry tree of an index dropped since stays out (item 8).
        let attached = self.index_trees();
        let mut kinds: Vec<Tree> = entry
            .trees()
            .map(|(kind, _)| Tree::of_kind(kind))
            .filter(|t| !matches!(t, Tree::Index(_)) || attached.contains(t))
            .collect();
        for tree in attached {
            if !kinds.contains(&tree) {
                kinds.push(tree);
            }
        }
        kinds[nexdb_lsm::version::PRIMARY_TREES..].sort();
        let version = Version::from_trees(kinds.into_iter().map(build).collect());
        drop(cur);
        let hook = std_lock(&self.install_hook).clone();
        if let Some(hook) = hook {
            hook();
        }
        {
            let mut d = std_lock(&self.durability);
            d.component = Some(entry.clone());
            d.uninstalled.retain(still);
            debug_assert_eq!(
                d.uninstalled.len(),
                uninstalled.len(),
                "manifest mutex held"
            );
        }
        self.swap_version(version, remove, uninstalled.len());
    }

    /// Runs one compaction of `tree` to completion (picking one if none is in progress) and
    /// installs it. Compactions wait until the table has an entry and no uninstalled runs.
    /// Returns whether one was installed (a stale install retires its outputs: `false`).
    ///
    /// # Errors
    ///
    /// A read error of an input (`StorageCorrupted`, `Io`), an output's I/O or the install's
    /// errors; the outputs are retired.
    pub(crate) fn compact(
        &self,
        tree: Tree,
        manifest: &std::sync::Mutex<Checkpointer>,
    ) -> Result<bool> {
        loop {
            match self.compact_step(tree, manifest, false)? {
                CompactStep::Nothing => return Ok(false),
                CompactStep::Stepped => {}
                CompactStep::Finished(installed) => return Ok(installed),
            }
        }
    }

    /// Phase 16: drains level 0 of the row tree, then rewrites every run of levels 1… once in
    /// place at the current horizon (no trivial moves; outputs split at the run target): the
    /// data of dropped columns leaves the runs (`Engine::lsm_compact_all`). The key tree holds
    /// no row values and is not rewritten.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table with uninstalled runs or no entry, or a level whose rewrite
    /// stayed stale 16 times; a compaction's error.
    pub(crate) fn compact_all(&self, manifest: &std::sync::Mutex<Checkpointer>) -> Result<()> {
        use std::collections::BTreeSet;
        let tree = Tree::Rows;
        let ids = |level: usize| -> BTreeSet<FileId> {
            self.load()
                .version
                .tree(tree)
                .level(level)
                .iter()
                .map(|r| r.id())
                .collect()
        };
        // Every run before the drain: the drain's merge rewrites (and nulls) the level-0 runs
        // and the level-1 runs they overlap into new runs, so only runs from before (a
        // trivially moved level-0 run keeps its id) still need their rewrite (code review of
        // item 4, finding 7); every run is rewritten once.
        let before: BTreeSet<FileId> = (0..LEVELS).flat_map(ids).collect();
        if let Some(e) = self.corruption() {
            return Err(e);
        }
        self.compact_level0(tree, manifest)?;
        for level in 1..LEVELS {
            let mut pending: BTreeSet<FileId> = ids(level).intersection(&before).copied().collect();
            let mut attempts = 0;
            while !pending.is_empty() {
                attempts += 1;
                if attempts > 16 {
                    return Err(Error::Unsupported {
                        message: format!("level {level} not rewritten after 16 attempts"),
                    });
                }
                {
                    let _rank = crate::locks::ranked(rank::MAINTENANCE);
                    let slot = self.compaction_state(tree);
                    let mut state = std_lock(&slot);
                    // A job in progress (a storage task's) runs to its install first: never
                    // overwrite it; the level is planned again after it.
                    if state.job.is_none() {
                        let root = self.load();
                        let h = Timestamp::new(self.lower.load(Ordering::Acquire));
                        let Some(plan) =
                            nexdb_lsm::Picker::rewrite(root.version.tree(tree), level, h, |r| {
                                pending.contains(&r.id())
                            })
                        else {
                            break; // the pending runs left the level (moved or merged)
                        };
                        if root.uninstalled > 0 || std_lock(&self.durability).component.is_none() {
                            return Err(Error::Unsupported {
                                message: "rewrite of a table with uninstalled runs or no entry"
                                    .to_owned(),
                            });
                        }
                        state.job = Some(self.compaction(plan, &self.config.compaction()));
                    }
                }
                self.compact(tree, manifest)?;
                // A corrupt tree compacts nothing: report it, and drop the planned job.
                if let Some(e) = self.corruption() {
                    if let Some(job) = std_lock(&self.compaction_state(tree)).job.take() {
                        self.retire(job.files().iter().copied());
                    }
                    return Err(e);
                }
                // Done only when the planned runs left the level, whichever compaction
                // installed (code review of item 4, finding 1).
                let present = ids(level);
                pending.retain(|id| present.contains(id));
            }
        }
        Ok(())
    }

    /// Compacts every level-0 run of `tree` into level 1 whatever the score, until level 0 is
    /// empty (measurement only, `EngineInner::lsm_drain_level0`): waits for the tree's
    /// compaction mutex, finishes a compaction in progress first, and plans level 0 again after
    /// every install, also after a stale one (code review of item 9, M2: one plan could leave
    /// level 0 non-empty). Returns whether one was installed.
    ///
    /// # Errors
    ///
    /// As [`Self::compact`]; `Unsupported` if the table has no entry or uninstalled runs (no
    /// compaction may run then) while level 0 holds runs, or if level 0 is not empty after 64
    /// rounds.
    pub(crate) fn compact_level0(
        &self,
        tree: Tree,
        manifest: &std::sync::Mutex<Checkpointer>,
    ) -> Result<bool> {
        let mut installed = false;
        for _ in 0..64 {
            {
                let _rank = crate::locks::ranked(rank::MAINTENANCE);
                let slot = self.compaction_state(tree);
                let mut state = std_lock(&slot);
                if state.job.is_none() {
                    let root = self.load();
                    let h = Timestamp::new(self.lower.load(Ordering::Acquire));
                    let Some(mut plan) = Picker::level0(root.version.tree(tree), h) else {
                        return Ok(installed); // level 0 is empty
                    };
                    plan.keep_tombstones = self.index_building(tree);
                    if root.uninstalled > 0 || std_lock(&self.durability).component.is_none() {
                        return Err(Error::Unsupported {
                            message: "level-0 drain of a table with uninstalled runs or no entry"
                                .to_owned(),
                        });
                    }
                    state.job = Some(self.compaction(plan, &self.config.compaction()));
                }
            }
            // The job set above, or one in progress (a storage task's): run it to its install.
            installed |= self.compact(tree, manifest)?;
        }
        Err(Error::Unsupported {
            message: "level 0 not drained after 64 compactions".to_owned(),
        })
    }

    /// What GC picking may do with `tree`'s level 0 (ADR 0037 rule 4): the traffic flag; idle
    /// by volume once neither traffic nor a run-writing flush of the tree came for
    /// `checkpoint_wal_bytes` of global WAL, with the WAL since `idle_push_at` (the tree's
    /// previous idle push-down) for the cost limit.
    ///
    /// A tree an explicit flushing checkpoint marked ([`Self::mark_explicit_idle`]) is idle
    /// without a cost limit while it has no traffic; traffic clears the mark (spec note 70).
    fn tree_activity(&self, tree: Tree, traffic: bool, idle_push_at: u64) -> TreeActivity {
        let now = self.env.wal_position();
        let mark = {
            let mut marks = std_lock(&self.flush_marks);
            if traffic {
                marks.explicit.remove(&tree);
            } else if marks.explicit.contains(&tree) {
                return TreeActivity::IDLE;
            }
            marks.flushed.get(&tree).copied().unwrap_or(0)
        };
        let idle = !traffic && now.saturating_sub(mark) >= self.config.checkpoint_wal_bytes;
        TreeActivity {
            traffic,
            idle_wal: idle.then(|| now.saturating_sub(idle_push_at)),
        }
    }

    /// The idle marks of the trees `runs` wrote into (a flush install; ADR 0037 rule 4).
    fn mark_flushed(&self, runs: &[(Tree, RunRef)]) {
        let now = self.env.wal_position();
        let mut marks = std_lock(&self.flush_marks);
        for (tree, _) in runs {
            marks.flushed.insert(*tree, now);
            marks.explicit.remove(tree);
        }
    }

    /// Spec note 70 (26a/4 follow-up): an explicit flushing checkpoint marks every tree of the
    /// table without traffic idle until its next run-writing flush, write or idle push-down
    /// from level 0, so the next storage step may push its tombstone-heavy level 0 down
    /// without waiting `checkpoint_wal_bytes` of WAL and the cost limit (the checkpoint's own
    /// flushes just reset the volume mark). Called after the checkpoint, holding no lock.
    pub(crate) fn mark_explicit_idle(&self) {
        let root = self.load();
        let quiet: Vec<Tree> = self
            .trees()
            .into_iter()
            .filter(|t| !Self::tree_traffic(&root, *t))
            .collect();
        drop(root);
        std_lock(&self.flush_marks).explicit.extend(quiet);
    }

    /// Rule B's traffic flag of `tree` (work item 9): this tree's part of the active or a
    /// frozen memtable holds an entry, so a flush into its level 0 is coming.
    fn tree_traffic(root: &LsmRoot, tree: Tree) -> bool {
        std::iter::once(&root.mem)
            .chain(root.frozen.iter().map(|f| &f.mem))
            .any(|m| m.has_entries(tree))
    }

    /// One step of `tree`'s compaction (storage step 4; review 13b-2.5): continue the
    /// in-progress one, or pick one, or install it once done. Each step reads at most 1 024
    /// input entries and writes at most one block. A **task** step skips while another holder
    /// has the tree's compaction mutex or while a failed compaction backs off; a helper's step
    /// waits for the mutex. A tree whose compaction met `StorageCorrupted` stops for good
    /// (review 13b-11: never rewrite around corrupt data).
    ///
    /// # Errors
    ///
    /// A read error of an input, an output's I/O or the install's errors; the outputs are
    /// retired.
    pub(crate) fn compact_step(
        &self,
        tree: Tree,
        manifest: &std::sync::Mutex<Checkpointer>,
        task: bool,
    ) -> Result<CompactStep> {
        let _rank = crate::locks::ranked(rank::MAINTENANCE);
        let slot = self.compaction_state(tree);
        let mut state = if task {
            match slot.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return Ok(CompactStep::Nothing),
            }
        } else {
            std_lock(&slot)
        };
        if std_lock(&self.corrupt).contains_key(&tree) {
            return Ok(CompactStep::Nothing);
        }
        if task && state.failures > 0 && self.env.clock.now() < state.retry_at {
            return Ok(CompactStep::Nothing);
        }
        let config = self.config.compaction();
        if state.job.is_none() {
            let root = self.load();
            if root.uninstalled > 0 || std_lock(&self.durability).component.is_none() {
                return Ok(CompactStep::Nothing);
            }
            let h = Timestamp::new(self.lower.load(Ordering::Acquire));
            let levels = root.version.tree(tree).clone();
            // Work item 9: writes since the last flush suppress level-0 push-downs, per tree:
            // only entries of this tree's part of the memtables (active or frozen) flush into
            // its level 0 (code review of item 9, M1: update-only traffic gives the key tree no
            // flush, so its level-0 tombstones must still be pushed down).
            let traffic = Self::tree_traffic(&root, tree);
            drop(root);
            let activity = self.tree_activity(tree, traffic, state.idle_push_at);
            // Phase 23 (ADR 0030 decision 3): a building index tree reserves its last level and
            // keeps its tombstones.
            let building = self.index_building(tree);
            let Some(plan) = state
                .picker
                .pick_rules(&levels, h, &config, activity, building)
            else {
                return Ok(CompactStep::Nothing);
            };
            state.job = Some(self.compaction(plan, &config));
        }
        let job = state.job.as_mut().expect("set above");
        if !job.is_done() {
            if let Err(e) = job.step(&*self.env.vfs, &mut || Self::allocate(manifest)) {
                let job = state.job.take().expect("in progress");
                self.retire(job.files().iter().copied());
                if matches!(e, Error::StorageCorrupted { .. }) {
                    std_lock(&self.corrupt).insert(tree, e.clone());
                    self.any_corrupt.store(true, Ordering::Release);
                    self.env
                        .counters
                        .corrupt_trees
                        .fetch_add(1, Ordering::Relaxed);
                    // Stalled committers of this table re-check (and fail fast).
                    self.env.progress.bump();
                } else {
                    state.failures = state.failures.saturating_add(1);
                    state.retry_at =
                        retry_after(self.env.clock.now(), self.env.backoff, state.failures);
                }
                return Err(e);
            }
            if !job.is_done() {
                return Ok(CompactStep::Stepped);
            }
        }
        let job = state.job.take().expect("done");
        // ADR 0037 rule 4: a push-down from level 0 that rewrites is an idle one (the picker
        // allows no other); its install moves the cost limit's mark.
        let idle_push = job.plan().level == 0 && job.plan().kind == CompactionKind::PushDown;
        let written = job.bytes_written();
        match self.install_compaction(tree, manifest, job) {
            Ok(installed) => {
                if installed && idle_push {
                    state.idle_push_at = self.env.wal_position();
                    // Spec note 70: the push-down consumes an explicit checkpoint's mark.
                    std_lock(&self.flush_marks).explicit.remove(&tree);
                    let counters = &self.env.counters;
                    counters.idle_push_downs.fetch_add(1, Ordering::Relaxed);
                    counters
                        .idle_push_down_bytes
                        .fetch_add(written, Ordering::Relaxed);
                }
                state.failures = 0;
                Ok(CompactStep::Finished(installed))
            }
            Err(e) => {
                state.failures = state.failures.saturating_add(1);
                state.retry_at =
                    retry_after(self.env.clock.now(), self.env.backoff, state.failures);
                Err(e)
            }
        }
    }

    /// The install of a finished compaction (manifest mutex): stale edits retire their
    /// outputs. Returns whether it installed.
    fn install_compaction(
        &self,
        tree: Tree,
        manifest: &std::sync::Mutex<Checkpointer>,
        job: Compaction,
    ) -> Result<bool> {
        let files = job.files().to_vec();
        let (kind, level) = (job.plan().kind, job.plan().level);
        let out = job.finish();
        let id = self.def.id;
        let mut handles = Vec::new();
        {
            let root = self.load();
            for run in &out.edit.added {
                if root.version.find(run.file.id).is_some() {
                    continue; // a trivial move keeps its handle
                }
                match self.env.open_run(run, tree, id, &self.schema().format) {
                    Ok(h) => handles.push(h),
                    Err(e) => {
                        let opened: HashSet<FileId> = handles.iter().map(|h| h.id()).collect();
                        self.retire(files.iter().copied().filter(|f| !opened.contains(f)));
                        return Err(e);
                    }
                }
            }
        }
        let (mut m, _rank) = lock_manifest(manifest);
        let current = match m.current().tables.get(&id) {
            Some(TableComponent::Lsm(e)) => e.clone(),
            _ => return Ok(false),
        };
        if !out.edit.is_current(&entry_tree(&current, tree)) {
            return Ok(false); // stale: the outputs' handles drop and retire them
        }
        let edit = ComponentEdit::ApplyLevelEdit {
            tree: tree.kind(),
            removed: out.edit.removed.clone(),
            level: out.edit.level,
            added: out.edit.added.clone(),
        };
        let entry = self.install_edit(&mut m, &edit)?;
        self.installed_locked(&entry, &handles, None);
        drop(m);
        self.compactions.fetch_add(1, Ordering::Relaxed);
        self.env
            .counters
            .compactions
            .fetch_add(1, Ordering::Relaxed);
        self.env
            .counters
            .compaction_bytes
            .fetch_add(out.stats.bytes_written, Ordering::Relaxed);
        if tree == Tree::Rows {
            self.env
                .counters
                .row_tree_bytes
                .fetch_add(out.stats.bytes_written, Ordering::Relaxed);
        }
        self.env
            .counters
            .record_compaction(kind, level, out.stats.bytes_written);
        Ok(true)
    }

    /// The row of `seq` visible at `ts` in `root`.
    /// The row of `seq` visible at `ts` in `root`, without its version's timestamp (Phase 25a,
    /// review of A5 8: a clean format-2 group then reads no timestamps).
    fn row_in(root: &LsmRoot, seq: u64, ts: Timestamp) -> Result<Option<Row>> {
        let found =
            nexdb_lsm::point_read_value(&root.row_mems(), root.version.rows(), &row_key(seq), ts)?;
        Ok(match found {
            Some(Some(RunValue::Row(row))) => Some(row),
            _ => None,
        })
    }

    /// The visible rows at `ts` among `ids` (`RowId` order) in `root`, by one batched point
    /// read of the row tree (Phase 21 item 7); with `slots`, run values are decoded projected.
    fn rows_in(
        root: &LsmRoot,
        ids: &[RowId],
        ts: Timestamp,
        slots: Option<&[usize]>,
    ) -> Result<Vec<(RowId, Timestamp, Row)>> {
        let keys: Vec<[u8; 8]> = ids.iter().map(|id| row_key(id.sequence)).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
        let mut found = Vec::new();
        multi_point_read_projected(
            &root.row_mems(),
            root.version.rows(),
            &refs,
            ts,
            slots,
            &mut found,
        )?;
        Ok(ids
            .iter()
            .zip(found)
            .filter_map(|(id, f)| match f {
                Some((t, Some(RunValue::Row(row)))) => Some((*id, t, row)),
                _ => None,
            })
            .collect())
    }

    /// Phase 25a item A10c: the visible rows at `ts` among `ids` (`RowId` order) in `root`,
    /// projected to `columns` of `def` as a batch: the newest versions in clean, dense groups
    /// gathered typed per touched group (`multi_point_read_columns`), every other row read per
    /// key and its slots pushed as `Row::slot` reads them (a short row's default); a slot
    /// `def` drops reads NULL. No `Row` is built for a gathered row.
    fn columns_in(
        root: &LsmRoot,
        ids: &[RowId],
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
    ) -> Result<Fetched> {
        // The slots read from storage: the columns `def` does not drop.
        let stored: Vec<usize> = columns
            .iter()
            .filter(|c| !def.is_dropped(**c))
            .map(|c| c.index())
            .collect();
        let types: Vec<nexdb_core::DataType> =
            stored.iter().map(|c| def.columns[*c].data_type).collect();
        let seqs: Vec<u64> = ids.iter().map(|id| id.sequence).collect();
        let fetch = nexdb_lsm::multi_point_read_columns(
            &root.row_mems(),
            root.version.rows(),
            &seqs,
            ts,
            &stored,
            &types,
        )?;
        if fetch.read.is_empty()
            && fetch.gathered.iter().all(|g| *g)
            && stored.len() == columns.len()
        {
            return Ok(Fetched::Columns(nexdb_core::Batch {
                row_ids: ids.to_vec(),
                columns: fetch.columns,
            }));
        }
        let mut row_ids = Vec::with_capacity(ids.len());
        let mut out: Vec<nexdb_core::Column> = columns
            .iter()
            .map(|c| nexdb_core::Column::with_capacity(def.columns[c.index()].data_type, ids.len()))
            .collect();
        // `out`'s column of each stored slot, in `stored` order.
        let at_out: Vec<usize> = (0..columns.len())
            .filter(|i| !def.is_dropped(columns[*i]))
            .collect();
        let dropped: Vec<usize> = (0..columns.len())
            .filter(|i| def.is_dropped(columns[*i]))
            .collect();
        // The gathered keys from `from` to `to` (exclusive) of `fetch.columns`, appended.
        let flush = |out: &mut [nexdb_core::Column], from: &mut Option<usize>, to: usize| {
            if let Some(f) = from.take() {
                for (s, &o) in at_out.iter().enumerate() {
                    out[o].append(&fetch.columns[s], f..to);
                }
            }
        };
        let mut read = fetch.read.iter().peekable();
        let (mut next, mut from) = (0, None);
        for (k, id) in ids.iter().enumerate() {
            if fetch.gathered[k] {
                row_ids.push(*id);
                from.get_or_insert(next);
                next += 1;
                for &i in &dropped {
                    out[i].push(&Value::Null);
                }
                continue;
            }
            flush(&mut out, &mut from, next);
            if let Some((_, _, value)) = read.next_if(|(j, ..)| *j == k)
                && let Some(RunValue::Row(row)) = value
            {
                row_ids.push(*id);
                for (col, c) in out.iter_mut().zip(columns) {
                    col.push(row.slot(def, *c));
                }
            }
        }
        flush(&mut out, &mut from, next);
        Ok(Fetched::Columns(nexdb_core::Batch {
            row_ids,
            columns: out,
        }))
    }

    /// **Test oracle** (item A10c): `multi_get`'s answer by the per-key path
    /// (`multi_point_read_projected`, then `chunked::shape`), the path before the gather.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn multi_get_per_key(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
    ) -> Result<Fetched> {
        let slots = crate::chunked::projected_slots(projection)?;
        let root = self.load();
        let rows = Self::rows_in(&root, ids, ts, slots.as_deref())?;
        Ok(crate::chunked::shape(rows, projection, None))
    }

    /// The owner of `key` visible at `ts` in `root`.
    fn owner_in(root: &LsmRoot, key: &[u8], ts: Timestamp) -> Result<Option<u64>> {
        let found = point_read(&root.key_mems(), root.version.keys(), key, ts)?;
        Ok(match found {
            Some((_, Some(RunValue::Owner(seq)))) => Some(seq),
            _ => None,
        })
    }

    /// A key-tree entry without its row at `ts`: `SnapshotTooOld` if the reader is below the
    /// horizon loaded **after** the miss (its pin was excluded; review 13b-2.7), else
    /// corruption.
    fn missing_row(&self, ts: Timestamp, key: &Key, seq: u64) -> Error {
        let horizon = Timestamp::new(self.lower.load(Ordering::Acquire));
        if ts < horizon {
            return Error::SnapshotTooOld {
                requested: ts,
                horizon,
            };
        }
        Error::StorageCorrupted {
            file: format!("table {}", self.def.name),
            offset: 0,
            reason: format!(
                "key {} names row {seq}, which has no row at {ts}",
                key.display(&self.def)
            ),
        }
    }
}

impl TableReader for LsmAuthority {
    fn lower(&self) -> Timestamp {
        Timestamp::new(self.lower.load(Ordering::Acquire))
    }

    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
        assert_outside_commit_section();
        let root = self.load();
        Self::row_in(&root, id.sequence, ts)
    }

    fn get_by_key(&self, ts: Timestamp, key: &Key) -> Result<Option<(RowId, Row)>> {
        assert_outside_commit_section();
        // One root for both trees (review 13b-6).
        let root = self.load();
        let Some(seq) = Self::owner_in(&root, key.as_bytes(), ts)? else {
            return Ok(None);
        };
        match Self::row_in(&root, seq, ts)? {
            Some(row) => Ok(Some((row_id(seq), row))),
            None => Err(self.missing_row(ts, key, seq)),
        }
    }

    fn key_owner(&self, ts: Timestamp, key: &Key) -> Result<Option<RowId>> {
        assert_outside_commit_section();
        let root = self.load();
        Ok(Self::owner_in(&root, key.as_bytes(), ts)?.map(row_id))
    }

    /// Phase 23 (ADR 0029 decision 3): one root; the merged index tree from `prefix`, runs
    /// skipped by their prefix filters; the first entry with the prefix visible at `ts`.
    fn index_probe(
        &self,
        ts: Timestamp,
        index: nexdb_core::IndexId,
        prefix: &Key,
    ) -> Result<Option<RowId>> {
        assert_outside_commit_section();
        let root = self.load();
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        let p = prefix.as_bytes();
        let mut cursor = MergeCursor::with_prefix(&root.log_mems(tree), levels, p)?;
        while let Some(kv) = cursor.next_key(ts)? {
            if !kv.key.starts_with(p) {
                break;
            }
            if let Some(RunValue::Owner(seq)) = kv.visible() {
                return Ok(Some(row_id(*seq)));
            }
        }
        Ok(None)
    }

    /// Phase 23: one root; at most `max` keys of the merged index tree walked from `after`
    /// (or the range's start), the visible ones kept.
    fn index_entries(
        &self,
        ts: Timestamp,
        index: nexdb_core::IndexId,
        range: &nexdb_core::KeyRange,
        after: Option<&Key>,
        max: usize,
    ) -> Result<crate::table::IndexChunk> {
        assert_outside_commit_section();
        let mut chunk = crate::table::IndexChunk::default();
        let root = self.load();
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        if range.is_empty() {
            return Ok(chunk);
        }
        let from = match after {
            Some(key) => Bound::Excluded(key.as_bytes()),
            None => bound_key(range.lower.as_ref()),
        };
        let mut cursor = MergeCursor::new(&root.log_mems(tree), levels, from)?;
        let mut walked = 0;
        while let Some(kv) = cursor.next_key(ts)? {
            let key = Key::from_bytes(&kv.key);
            if !range.contains(&key) {
                break; // past the upper bound (the walk starts inside the range)
            }
            walked += 1;
            if let Some(RunValue::Owner(seq)) = kv.visible() {
                chunk.entries.push((key.clone(), row_id(*seq)));
            }
            chunk.last = Some(key);
            if walked == max.max(1) {
                chunk.more = true;
                break;
            }
        }
        Ok(chunk)
    }

    /// Phase 21 item 7: one root for the call and one batched point read of the row tree
    /// (`multi_point_read`; the table holds no lock, so no work bound splits it), projected
    /// for `Projection::Columns`.
    fn multi_get(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
    ) -> Result<Fetched> {
        assert_outside_commit_section();
        // A real check (review of items 5–8b): one pass, cheaper than sorting.
        assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "multi_get ids strictly ascending"
        );
        let slots = crate::chunked::projected_slots(projection)?;
        let root = self.load();
        if let Projection::Columns { def, columns } = projection {
            return Self::columns_in(&root, ids, ts, def, columns);
        }
        let rows = Self::rows_in(&root, ids, ts, slots.as_deref())?;
        Ok(crate::chunked::shape(rows, projection, None))
    }

    /// Phase 15: `Projection::Columns` over the whole table is the columnar merge over the
    /// memtables and runs of one root (`colscan`), for column-format runs and 13b entries runs
    /// alike; every other shape walks the row tree with one merge cursor of one root for the
    /// whole read (`LsmRowScan`, Phase 21 review of items 5–8b).
    fn scan<'a>(
        &'a self,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: Option<&'a ValueRange>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        assert_outside_commit_section();
        let Projection::Columns { def, columns } = projection else {
            return LsmRowScan::open(self, ts, range, projection, filter);
        };
        if range != RowIdRange::all() {
            return LsmRowScan::open(self, ts, range, projection, filter);
        }
        let positions = crate::chunked::column_positions(def, columns, filter)?;
        let counters = self.env.counters.clone();
        let sink = Box::new(move |s: colscan::ColumnScanStats| {
            use std::sync::atomic::Ordering::Relaxed;
            counters
                .column_blocks_read
                .fetch_add(s.blocks_read, Relaxed);
            counters.column_bytes_read.fetch_add(s.bytes_read, Relaxed);
            counters
                .column_values_decoded
                .fetch_add(s.values_decoded, Relaxed);
            counters
                .column_values_skipped
                .fetch_add(s.values_skipped, Relaxed);
            counters.scan.add(&s.scan);
        });
        let filter = filter.map(|f| (f.column.index(), f.clone()));
        if colscan::merge_all_forced() {
            // The Phase 15 merge, the oracle of Phase 25a's scan (tests only).
            return Ok(Box::new(colscan::LsmColumnScan::merge_all(
                self.load(),
                ts,
                &self.schema().format,
                def,
                &positions,
                filter,
                sink,
            )?));
        }
        Ok(Box::new(colscan::LsmColumnScan::new(
            self.load(),
            ts,
            &self.schema().format,
            def,
            &positions,
            filter,
            sink,
        )?))
    }

    fn key_range<'a>(
        &'a self,
        ts: Timestamp,
        range: &'a KeyRange,
        projection: Projection<'a>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        crate::chunked::key_range(self, ts, range, projection)
    }
}

/// Walks at most `max ≥ 1` keys of `cursor` (the row tree) at `ts`, stopping after `until`;
/// `pending` holds a key read but not yet taken (the first key of the next chunk).
fn walk_rows(
    cursor: &mut MergeCursor,
    pending: &mut Option<nexdb_lsm::KeyVersion>,
    ts: Timestamp,
    until: Option<RowId>,
    max: usize,
) -> Result<crate::chunked::RowsChunk> {
    let mut chunk = crate::chunked::RowsChunk::default();
    let mut visited = 0;
    loop {
        let kv = match pending.take() {
            Some(kv) => kv,
            None => match cursor.next_key(ts)? {
                Some(kv) => kv,
                None => return Ok(chunk), // the end of the tree: `more` stays false
            },
        };
        let seq = nexdb_lsm::key::row_sequence(&kv.key).expect("row keys are 8 bytes");
        if until.is_some_and(|u| seq > u.sequence) {
            return Ok(chunk);
        }
        if visited == max {
            *pending = Some(kv);
            chunk.more = true;
            return Ok(chunk);
        }
        visited += 1;
        chunk.last = Some(row_id(seq));
        if let Some((t, Some(RunValue::Row(row)))) = kv.version {
            chunk.rows.push((row_id(seq), t, row));
        }
    }
}

/// A row-tree scan of an LSM table (Phase 21 review of items 5–8b): one root and one merge
/// cursor for the read's life, so a stream keeps its position (and the root's runs) between
/// chunks instead of loading a root and seeking a new cursor per chunk.
struct LsmRowScan<'a> {
    _root: crate::sync::Arc<LsmRoot>,
    cursor: MergeCursor,
    /// The key read past the previous chunk's end.
    pending: Option<nexdb_lsm::KeyVersion>,
    ts: Timestamp,
    until: Option<RowId>,
    projection: Projection<'a>,
    filter: Option<&'a ValueRange>,
    done: bool,
}

impl<'a> LsmRowScan<'a> {
    fn open(
        table: &LsmAuthority,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: Option<&'a ValueRange>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        crate::chunked::check_read(projection, filter)?;
        let root = table.load();
        let from = range.after.map(|id| row_key(id.sequence));
        let bound = from
            .as_ref()
            .map_or(Bound::Unbounded, |k| Bound::Excluded(&k[..]));
        let cursor = MergeCursor::new(&root.row_mems(), root.version.rows(), bound)?;
        Ok(Box::new(LsmRowScan {
            _root: root,
            cursor,
            pending: None,
            ts,
            until: range.until,
            projection,
            filter,
            done: false,
        }))
    }
}

impl ChunkedRead for LsmRowScan<'_> {
    fn next_chunk(&mut self, max: usize) -> Result<crate::table::ReadChunk> {
        crate::chunked::check_chunk_max(max)?;
        assert_outside_commit_section();
        if self.done {
            return Ok(crate::table::ReadChunk {
                fetched: crate::chunked::shape(Vec::new(), self.projection, None),
                examined_through: None,
                more: false,
            });
        }
        let chunk = walk_rows(
            &mut self.cursor,
            &mut self.pending,
            self.ts,
            self.until,
            max,
        )?;
        self.done = !chunk.more;
        Ok(crate::table::ReadChunk {
            fetched: crate::chunked::shape(chunk.rows, self.projection, self.filter),
            examined_through: chunk.last,
            more: chunk.more,
        })
    }
}

/// The hold primitives of the LSM table (Phase 21 item 5; item 7 batches the point reads of
/// `key_chunk` and `ids_chunk`): one root load each, no table lock.
impl crate::chunked::ChunkSource for LsmAuthority {
    fn row_chunk(
        &self,
        ts: Timestamp,
        range: RowIdRange,
        max: usize,
    ) -> Result<crate::chunked::RowsChunk> {
        assert_outside_commit_section();
        crate::chunked::check_chunk_max(max)?;
        let root = self.load();
        let from = range.after.map(|id| row_key(id.sequence));
        let bound = from
            .as_ref()
            .map_or(Bound::Unbounded, |k| Bound::Excluded(&k[..]));
        let mut cursor = MergeCursor::new(&root.row_mems(), root.version.rows(), bound)?;
        walk_rows(&mut cursor, &mut None, ts, range.until, max)
    }

    fn key_chunk(
        &self,
        ts: Timestamp,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
        slots: Option<&[usize]>,
    ) -> Result<crate::chunked::KeysChunk> {
        assert_outside_commit_section();
        crate::chunked::check_chunk_max(max)?;
        let upper = bound_key(range.upper.as_ref());
        let below_upper = |k: &[u8]| match upper {
            Bound::Included(u) => k <= u,
            Bound::Excluded(u) => k < u,
            Bound::Unbounded => true,
        };
        let from = match after {
            Some(key) => Bound::Excluded(key.as_bytes()),
            None => bound_key(range.lower.as_ref()),
        };
        // One root for both trees (review 13b-6).
        let root = self.load();
        let mut cursor = MergeCursor::new(&root.key_mems(), root.version.keys(), from)?;
        let mut chunk = crate::chunked::KeysChunk::default();
        // Phase 21 item 7: walk the keys first, then read their rows by one batched point read
        // of the row tree in the same root, and emit in key order.
        let mut owners: Vec<(Box<[u8]>, u64)> = Vec::new();
        let mut walked = 0;
        let mut last = None;
        let mut end = false;
        while walked < max {
            let Some(kv) = cursor.next_key(ts)? else {
                end = true;
                break;
            };
            if !below_upper(&kv.key) {
                end = true;
                break;
            }
            walked += 1;
            if let Some(RunValue::Owner(seq)) = kv.visible() {
                owners.push((kv.key.clone(), *seq));
            }
            last = Some(kv.key);
        }
        let mut seqs: Vec<u64> = owners.iter().map(|(_, s)| *s).collect();
        seqs.sort_unstable();
        seqs.dedup();
        let ids: Vec<RowId> = seqs.iter().map(|s| row_id(*s)).collect();
        let rows = Self::rows_in(&root, &ids, ts, slots)?;
        for (key, seq) in owners {
            match rows.binary_search_by_key(&seq, |(id, _, _)| id.sequence) {
                Ok(i) => chunk.rows.push(rows[i].clone()),
                Err(_) => {
                    return Err(self.missing_row(ts, &Key::from_bytes(&key), seq));
                }
            }
        }
        if end {
            return Ok(chunk);
        }
        chunk.resume = match last {
            // A tree key that is no key of the table is corruption (checked once per chunk).
            Some(k) => Some(
                Some(Key::from_bytes(&k))
                    .filter(|key| key.decode(&self.def).is_some())
                    .ok_or_else(|| Error::StorageCorrupted {
                        file: format!("table {}", self.def.id),
                        offset: 0,
                        reason: "an undecodable primary key in the key tree".to_owned(),
                    })?,
            ),
            None => None,
        };
        Ok(chunk)
    }

    fn ids_chunk(&self, ts: Timestamp, ids: &[RowId]) -> Result<Vec<(RowId, Timestamp, Row)>> {
        assert_outside_commit_section();
        Self::rows_in(&self.load(), ids, ts, None)
    }

    fn batch(&self) -> usize {
        self.batch
    }
}

impl ApplySink for LsmAuthority {
    fn sequence_allocated(&self) -> bool {
        self.next_sequence.load(Ordering::Relaxed) != 0
    }

    /// Phase 23: the index's entries are complete (created so, or recovered `Ready`): its
    /// state becomes `Backfilled` (persisted by the next install or checkpoint).
    fn index_backfilled(&self, index: nexdb_core::IndexId) {
        if let Some(st) = std_lock(&self.index_states).get_mut(&index) {
            *st = IndexTreeState::Backfilled;
        }
    }

    /// Phase 23 item 8: the index's tree leaves the table: no key log in the active memtable
    /// from now on (frozen ones keep theirs until flushed; their entries leave with the
    /// tree), no tree in the next `Version`, and none in the next manifest edit, which lists
    /// only attached indexes. Its runs retire once no root holds them.
    fn index_dropped(&self, index: nexdb_core::IndexId, ts: Timestamp) {
        let _ = ts;
        let tree = Tree::Index(index);
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        if std_lock(&self.index_states).remove(&index).is_none() {
            return;
        }
        w.logs.retain(|(t, _)| *t != tree);
        let mem = Self::mem_root(&w);
        let added = mem.bytes;
        let old = self
            .publisher
            .publish_mem_and_version(&self.locks, mem, |v| v.clone().retain_trees(|t| t != tree));
        drop(w);
        self.env.counters.memtable_delta(added, old.mem.bytes);
        drop(old);
        std_lock(&self.corrupt).remove(&tree);
        std_lock(&self.compaction).remove(&tree);
        std_lock(&self.complete).remove(&index);
    }

    fn index_is_backfilled(&self, index: nexdb_core::IndexId) -> bool {
        std_lock(&self.index_states).get(&index) == Some(&IndexTreeState::Backfilled)
    }

    /// Item 7b: separate from the tree's `Backfilled` state, set in the commit section.
    fn set_index_complete(&self, index: nexdb_core::IndexId) {
        // Review of 8, 7b, 9 (L2): never for an index the table no longer holds.
        let states = std_lock(&self.index_states);
        if states.contains_key(&index) {
            std_lock(&self.complete).insert(index);
        }
    }

    fn index_complete(&self, index: nexdb_core::IndexId) -> bool {
        std_lock(&self.complete).contains(&index)
    }

    /// Phase 23 (ADR 0029 decision 1): the index's tree joins the table. A tree the version
    /// has already (opened from the manifest entry) is kept, with its state; else an empty
    /// one is added (`Building`) with a key log in the active memtable, published in one
    /// root. Later commits write its entries (`apply`); the next install or checkpoint lists
    /// it in the entry.
    fn supports_ordered_indexes(&self) -> bool {
        true
    }

    fn index_added(
        &self,
        def: &nexdb_core::IndexDef,
        table: &TableDef,
        ts: Timestamp,
    ) -> Result<()> {
        let _ = (table, ts);
        if !def.is_ordered() {
            return Err(Error::Unsupported {
                message: format!("index {:?} is not an ordered index", def.name),
            });
        }
        let tree = Tree::Index(def.id);
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        std_lock(&self.index_states)
            .entry(def.id)
            .or_insert(IndexTreeState::Building);
        if w.logs.iter().all(|(t, _)| *t != tree) {
            w.logs.push((
                tree,
                KeyLogWriter::new(self.chunk_entries, self.chunk_entries),
            ));
            w.logs[1..].sort_by_key(|(t, _)| *t);
        }
        let mem = Self::mem_root(&w);
        let added = mem.bytes;
        let id = self.def.id;
        let old = self
            .publisher
            .publish_mem_and_version(&self.locks, mem, |v| {
                if v.get(tree).is_some() {
                    v.clone()
                } else {
                    v.with_tree(Levels::empty(tree, id))
                }
            });
        drop(w);
        self.env.counters.memtable_delta(added, old.mem.bytes);
        drop(old);
        Ok(())
    }

    fn allocate_sequence(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::Relaxed)
    }

    fn supports_updates(&self) -> bool {
        true
    }

    /// The corrupt-tree fast fail (review 13b-11): once a tree of this table met corrupt data,
    /// commits that write the table fail with that `StorageCorrupted` (its memtables could
    /// never be flushed into the tree). The write stall itself is the engine's
    /// (`crate::storage`), beside this check in `Txn::prepare`.
    fn admit_write(&self) -> Result<()> {
        match self.corruption() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]) {
        debug_assert!(
            !mutations.is_empty(),
            "an apply carries the table's mutations"
        );
        let mut w = self.locks.lock(&self.writer, LockClass::Authority);
        debug_assert!(
            commit_ts.get() > self.applied.load(Ordering::Relaxed),
            "commits apply in order"
        );
        let mut retained = None;
        for a in mutations {
            let m = a.mutation;
            debug_assert_eq!(m.table, self.def.id, "mutation of another table");
            let seq = m.row_id.sequence;
            self.next_sequence.fetch_max(seq + 1, Ordering::Relaxed);
            self.committed_next.fetch_max(seq + 1, Ordering::Relaxed);
            let prev = a.prev.map_or(0, |p| u64::from(p.len));
            // Phase 22: the after-image (a put's row or a patch's resolved image); an update or
            // a patch writes no key-tree entry (its key is unchanged).
            debug_assert!(
                a.row.is_some() || matches!(m.op, nexdb_log::MutationOp::Delete),
                "engine bug: {:?} without its after-image",
                m.row_id
            );
            match a.row {
                Some(row) => {
                    w.rows.append(m.row_id, commit_ts, Some(row.values()));
                    if a.prev.is_none() {
                        let key: std::sync::Arc<[u8]> = self.def.key_of(row).as_bytes().into();
                        w.keys().append(key, commit_ts, Some(seq));
                    }
                    let new = nexdb_log::codec::row_len(row) as u64;
                    self.live_bytes.fetch_add(new, Ordering::Relaxed);
                }
                None => {
                    w.rows.append(m.row_id, commit_ts, None);
                    debug_assert!(a.prev.is_some(), "a delete supersedes a live row");
                    if let Some(p) = a.prev {
                        w.keys().append(p.key.as_bytes().into(), commit_ts, None);
                    }
                }
            }
            // Phase 23 (ADR 0029 decision 5): the index entries, a tombstone of the old one and
            // a put of the new; a delta of an index the table does not hold is skipped.
            for d in a.index {
                let tree = Tree::Index(d.index);
                if let Some((_, log)) = w.logs.iter_mut().find(|(t, _)| *t == tree) {
                    if let Some(old) = &d.old {
                        log.append(old.as_bytes().into(), commit_ts, None);
                    }
                    if let Some(new) = &d.new {
                        log.append(new.as_bytes().into(), commit_ts, Some(seq));
                    }
                }
            }
            if a.prev.is_some() {
                self.live_bytes.fetch_sub(prev, Ordering::Relaxed);
                retained
                    .get_or_insert_with(|| self.locks.lock(&self.retained, LockClass::Authority))
                    .push(commit_ts, prev);
            }
        }
        drop(retained);
        w.first_ts.get_or_insert(commit_ts);
        if w.first_wal.is_none() {
            // Once per memtable: the WAL-retention rule's position (this commit's record is
            // appended already).
            w.first_wal = Some(self.env.wal_position());
        }
        let mem = Self::mem_root(&w);
        if mem.bytes >= self.config.memtable_bytes() {
            // One large transaction lands in one memtable; the freeze follows its apply.
            self.freeze_locked(&mut w, commit_ts);
        } else {
            self.publish_mem(mem, None);
        }
        drop(w);
        self.applied.store(commit_ts.get(), Ordering::Release);
    }

    fn applied_through(&self) -> Timestamp {
        Timestamp::new(self.applied.load(Ordering::Acquire))
    }

    /// Phase 16: the table's definition from `ts` on (inside the commit section; replay). A
    /// shape change of the memtable's columns (`ADD`) freezes a non-empty active memtable with
    /// the old schema and starts a new generation with the new types.
    fn schema_changed(&self, def: &TableDef, ts: Timestamp) {
        let next = std::sync::Arc::new(SchemaSnapshot::new(def, ts));
        let mut guard = self.locks.lock(&self.writer, LockClass::Authority);
        let w: &mut MemWriter = &mut guard;
        let old = self.schema();
        let new_types = old.mem_schema.types() != next.mem_schema.types();
        if new_types && !w.is_empty() {
            // At the DDL's own timestamp (P7): the table's last commit may lie below it.
            self.freeze_locked(w, ts);
        }
        // The atomic first: `storage_view` reads it without the mutex (code review of item 4,
        // finding 4).
        self.schema_changed_at.store(ts.get(), Ordering::Release);
        *std_lock(&self.schema) = next;
        if new_types {
            *w = self.fresh_writer(&w.trees());
            self.publish_mem(Self::mem_root(w), None);
        }
    }
}

impl DurableComponent for LsmAuthority {
    fn component(&self) -> Option<TableComponent> {
        std_lock(&self.durability)
            .component
            .clone()
            .map(TableComponent::Lsm)
    }

    fn needs_write(&self) -> bool {
        std_lock(&self.durability).component.is_none()
    }

    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
        // Work item 9: the active memtable is frozen only if the table has no entry yet (its
        // creating `Replace` must cover everything up to `C`), before the storage starts
        // (recovery's re-persist names the replayed tail), if uninstalled runs exist (their
        // naming edit raises `replay_from` to `C`), or if it holds back at least half of
        // `checkpoint_wal_bytes` of WAL. Otherwise it stays active and the ticket keeps the
        // WAL: `replay_from` is not raised past it.
        let needs_write = std_lock(&self.durability).component.is_none();
        let root = self.load();
        let uninstalled = root.uninstalled > 0;
        // The WAL the table holds back starts where its `replay_from` will be after this
        // checkpoint's flushes: the newest frozen memtable's freeze point, else the entry's.
        let base = root
            .frozen
            .first()
            .map_or(self.replay_wal.load(Ordering::Relaxed), |f| f.freeze_wal);
        drop(root);
        let wal = self.env.wal_position();
        let keeps_wal = {
            let mut w = self.locks.lock(&self.writer, LockClass::Authority);
            debug_assert!(
                self.applied.load(Ordering::Relaxed) <= ts.get(),
                "the capture is at or above the last applied commit"
            );
            let empty = w.is_empty();
            let lag = wal.saturating_sub(base);
            // Phase 16: never for a definition newer than the durable one (replay would feed
            // the kept WAL to a table opened with the older definition).
            let eligible = !needs_write
                && !uninstalled
                && self.storage_started()
                && self.durable(&self.schema());
            let keep = !empty && eligible && lag < self.config.checkpoint_wal_bytes / 2;
            if !empty && !keep {
                if eligible {
                    // Frozen by the WAL bound alone (code review of item 9, L5: counted).
                    self.env
                        .counters
                        .wal_bound_freezes
                        .fetch_add(1, Ordering::Relaxed);
                }
                self.freeze_locked(&mut w, ts);
            }
            keep
        };
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let live = self.live_bytes.load(Ordering::Relaxed);
        std_lock(&self.durability).capture = Some(Capture {
            token,
            ts,
            live,
            wal,
        });
        // Uninstalled runs are read from the published root (review of 13b item 1, finding 1).
        let root = self.load();
        // Phase 23: an attached index tree the entry does not list yet must be named (an index
        // created at or below `C` is listed by every entry with `replay_from ≥ C`).
        let unlisted = {
            let d = std_lock(&self.durability);
            d.component
                .as_ref()
                .is_some_and(|e| e.index_states() != self.index_list())
        };
        let dirty = needs_write || !root.frozen.is_empty() || root.uninstalled > 0 || unlisted;
        CheckpointTicket {
            ts,
            next_sequence,
            dirty,
            token,
            keeps_wal,
        }
    }

    fn write_checkpoint(
        &self,
        ticket: &CheckpointTicket,
        _pin_ts: Timestamp,
        files: &mut ComponentFiles<'_>,
    ) -> Result<ComponentEdit> {
        // The test-only checkpoint hook (deterministic interleaving), before the flush mutex.
        files.before_read();
        let manifest = files.manifest();
        let c = ticket.ts;
        let _rank = crate::locks::ranked(rank::MAINTENANCE);
        let mut state = std_lock(&self.flush);
        // Frozen memtables at or below `C`, oldest first, each with its own install.
        loop {
            let oldest = self.load().frozen.last().map(|f| f.freeze_ts);
            match oldest {
                Some(f) if f <= c => {
                    self.flush_locked(&mut state, manifest)?;
                }
                _ => break,
            }
        }
        let (_m, _mrank) = lock_manifest(manifest);
        // Phase 23 (review of item 6a, L3): the attached index trees, read under the manifest
        // mutex. An index attached at or below `C` was attached before the capture; one
        // attached later may be listed too (its tree is empty at `C`).
        let indexes = self.index_list();
        let d = std_lock(&self.durability);
        let live = match d.capture {
            Some(c) if c.token == ticket.token => c.live,
            _ => {
                debug_assert!(false, "engine bug: a ticket without its capture");
                self.live_bytes.load(Ordering::Relaxed)
            }
        };
        if ticket.keeps_wal {
            // Work item 9: the active memtable was not frozen at `C`, so `replay_from` stays
            // at the newest flushed freeze point (the flushes above installed their own). No
            // uninstalled run existed at the capture; one installed since (Phase 16: a flush of
            // a schema newer than the durable one) is of a memtable frozen after `C`, which
            // this checkpoint does not name.
            debug_assert!(d.component.is_some() && d.uninstalled.iter().all(|u| u.freeze_ts > c));
            return Ok(ComponentEdit::RaiseReplayFrom {
                ts: Timestamp::ZERO,
                next_sequence: 0,
            });
        }
        let named: Vec<&Uninstalled> = d
            .uninstalled
            .iter()
            .take_while(|u| u.freeze_ts <= c)
            .collect();
        let oldest_first = |tree: Tree| -> Vec<RunRef> {
            named.iter().filter_map(|u| u.run(tree).cloned()).collect()
        };
        Ok(match &d.component {
            Some(e) if named.is_empty() && e.index_states() == indexes => {
                ComponentEdit::RaiseReplayFrom {
                    ts: c,
                    next_sequence: ticket.next_sequence,
                }
            }
            Some(_) => ComponentEdit::AddL0Runs {
                indexes: indexes.clone(),
                // Phase 23 item 8: not the runs of an index dropped since.
                runs: named
                    .iter()
                    .flat_map(|u| u.runs.iter())
                    .filter(|(t, _)| match t {
                        Tree::Index(i) => indexes.iter().any(|(x, _)| x == i),
                        Tree::Rows | Tree::Keys => true,
                    })
                    .map(|(t, r)| (t.kind(), r.clone()))
                    .collect(),
                ts: c,
                next_sequence: ticket.next_sequence,
                live_bytes: live,
            },
            None => {
                // The creating entry (13a open item's resolution): level 0 newest first.
                let mut entry = LsmEntry::empty(self.def.id, c, ticket.next_sequence, live);
                entry.merge_indexes(&indexes);
                let kinds: Vec<_> = entry.trees().map(|(kind, _)| kind).collect();
                for kind in kinds {
                    let mut runs = oldest_first(Tree::of_kind(kind));
                    runs.reverse();
                    if let Some(tree) = entry.tree_mut(kind) {
                        *tree = LsmTree { levels: vec![runs] };
                    }
                }
                ComponentEdit::Replace(TableComponent::Lsm(entry))
            }
        })
    }

    fn installed(&self, entry: &TableComponent) {
        match entry {
            TableComponent::Lsm(e) => {
                // A checkpoint that raised the entry to its `C` moves the table's WAL position.
                let capture = std_lock(&self.durability).capture;
                if let Some(c) = capture.filter(|c| e.replay_from >= c.ts) {
                    self.replay_wal.fetch_max(c.wal, Ordering::Relaxed);
                }
                self.installed_locked(e, &[], None);
            }
            TableComponent::FullState(_) => {
                unreachable!(
                    "engine bug: a full-state entry for LSM table {}",
                    self.def.id
                )
            }
        }
    }

    fn checkpoint_installed(&self, c: Timestamp) {
        self.durable_through.fetch_max(c.get(), Ordering::AcqRel);
    }

    fn end_replay(&self, visible_ts: Timestamp) {
        debug_assert!(
            self.applied.load(Ordering::Relaxed) <= visible_ts.get(),
            "replay ends at the last record"
        );
        self.applied.store(visible_ts.get(), Ordering::Release);
        self.lower.fetch_max(visible_ts.get(), Ordering::AcqRel);
    }
}

impl Gc for LsmAuthority {
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep {
        self.lower.fetch_max(horizon.get(), Ordering::AcqRel);
        let more = {
            let mut log = self.locks.lock(&self.retained, LockClass::Authority);
            let more = log.pop(horizon, max);
            log.work(max.max(1));
            more
        };
        let coarsening = {
            let mut log = self.locks.lock(&self.retained, LockClass::Authority);
            let merges = log.coarsen(max);
            log.work(merges);
            log.coarsening()
        };
        PruneStep {
            stats: GcStats {
                horizon,
                ..GcStats::default()
            },
            // GC keeps stepping (bounded steps) until the coarsening ends, so the log stays
            // bounded under a stuck horizon (review of 13b item 5).
            more: more || coarsening,
        }
    }

    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64 {
        let log = self.locks.lock(&self.retained, LockClass::Authority);
        log.cum_at(conflict).saturating_sub(log.cum_at(version))
    }

    fn live_bytes(&self) -> u64 {
        self.live_bytes.load(Ordering::Relaxed)
    }

    fn retained_values(
        &self,
        horizon: Timestamp,
        column: ColumnId,
        default: &Value,
        rows: &[RowId],
        max: usize,
    ) -> Result<RetainedBatch> {
        assert_outside_commit_section();
        // `applied` before the root (review 13b-7): the root covers it.
        let applied = Timestamp::new(self.applied.load(Ordering::Acquire));
        let root = self.load();
        let lower = Timestamp::new(self.lower.load(Ordering::Acquire));
        let mut batch = RetainedBatch {
            applied_through: applied,
            pruned_at: lower,
            ..RetainedBatch::default()
        };
        let column = column.index();
        let mems = root.row_mems();
        let mut work = 0;
        for id in rows {
            let all = versions(&mems, root.version.rows(), &row_key(id.sequence))?;
            // The version visible at the horizon and every newer one.
            let mut retained: Vec<_> = Vec::new();
            for (t, v) in all {
                let at_or_below = t <= horizon;
                retained.push((t, v));
                if at_or_below {
                    break;
                }
            }
            // A row deleted at or below the pruned point is reclaimed (as the reference's
            // prune removes its chain).
            if let [(t, None)] = retained.as_slice()
                && *t <= lower
            {
                retained.clear();
            }
            let len = retained.len();
            let Some(cost) = retained_cost(batch.examined, work, len, max) else {
                break;
            };
            work += cost;
            batch.examined += 1;
            if len == 0 {
                continue;
            }
            if len > WORK_BOUND {
                batch.rows.push((*id, None));
                continue;
            }
            let value = |v: &Option<RunValue>| match v {
                Some(RunValue::Row(r)) => Some(r.get_or(column, default).clone()),
                _ => None,
            };
            let values: BTreeSet<Value> = retained.iter().filter_map(|(_, v)| value(v)).collect();
            let r = RetainedValues {
                values,
                latest: value(&retained[0].1),
                settled: len == 1 && retained[0].0 <= horizon,
            };
            batch.rows.push((*id, Some(r)));
        }
        Ok(batch)
    }
}

impl TableProbe for LsmAuthority {
    fn version_count(&self) -> usize {
        let root = self.load();
        let mem: usize = std::iter::once(&root.mem)
            .chain(root.frozen.iter().map(|f| &f.mem))
            .map(|m| m.rows.version_count())
            .sum();
        mem + usize::try_from(root.version.rows().entries()).unwrap_or(usize::MAX)
    }

    fn key_count(&self) -> usize {
        let root = self.load();
        let mem: usize = std::iter::once(&root.mem)
            .chain(root.frozen.iter().map(|f| &f.mem))
            .map(|m| m.keys().len())
            .sum();
        mem + usize::try_from(root.version.keys().entries()).unwrap_or(usize::MAX)
    }

    fn latest(&self) -> Result<Vec<(RowId, Timestamp, Row)>> {
        crate::table::latest_rows(self, self.applied_through())
    }

    fn lsm(&self) -> Option<&dyn crate::table::LsmProbe> {
        Some(self)
    }
}

#[cfg(all(test, not(loom)))]
impl LsmAuthority {
    /// Whether the active memtable is empty (tests).
    pub(crate) fn active_is_empty(&self) -> bool {
        self.load().mem.is_empty()
    }

    /// Retained-log entries (tests).
    pub(crate) fn retained_len(&self) -> usize {
        crate::sync::lock(&self.retained).len()
    }
}

#[cfg(all(test, not(loom)))]
mod tests;

impl crate::table::LsmProbe for LsmAuthority {
    fn flush_oldest(&self, manifest: &std::sync::Mutex<Checkpointer>) -> Result<bool> {
        LsmAuthority::flush_oldest(self, manifest)
    }
    fn compact(&self, tree: Tree, manifest: &std::sync::Mutex<Checkpointer>) -> Result<bool> {
        LsmAuthority::compact(self, tree, manifest)
    }
    fn compact_level0(
        &self,
        tree: Tree,
        manifest: &std::sync::Mutex<Checkpointer>,
    ) -> Result<bool> {
        LsmAuthority::compact_level0(self, tree, manifest)
    }
    fn status(&self) -> LsmStatus {
        LsmAuthority::status(self)
    }
    fn group_histogram(&self) -> Result<Vec<u64>> {
        LsmAuthority::group_histogram(self)
    }
    fn row_runs(&self) -> Vec<std::sync::Arc<nexdb_lsm::RunHandle>> {
        let root = self.load();
        (0..LEVELS)
            .flat_map(|l| root.version.rows().level(l).to_vec())
            .collect()
    }
    fn trees(&self) -> Vec<Tree> {
        LsmAuthority::trees(self)
    }
    fn run_ids(&self) -> BTreeSet<FileId> {
        LsmAuthority::run_ids(self)
    }
    fn set_install_hook(&self, hook: Option<InstallHook>) {
        LsmAuthority::set_install_hook(self, hook);
    }
    fn set_flush_hook(&self, hook: Option<InstallHook>) {
        LsmAuthority::set_flush_hook(self, hook);
    }
}

impl crate::table::TableStorage for LsmAuthority {
    fn table(&self) -> nexdb_core::TableId {
        LsmAuthority::table(self)
    }
    fn config(&self) -> &LsmConfig {
        LsmAuthority::config(self)
    }
    fn start_storage(&self) {
        LsmAuthority::start_storage(self);
    }
    fn storage_started(&self) -> bool {
        LsmAuthority::storage_started(self)
    }
    fn storage_view(&self) -> StorageView {
        LsmAuthority::storage_view(self)
    }
    fn trees(&self) -> Vec<Tree> {
        LsmAuthority::trees(self)
    }
    fn backfill_write(
        &self,
        index: nexdb_core::IndexId,
        t0: Timestamp,
        entries: &mut dyn Iterator<Item = Result<(Box<[u8]>, u64)>>,
        split: bool,
        manifest: &std::sync::Mutex<Checkpointer>,
        files: &mut Vec<FileId>,
    ) -> Result<Vec<RunRef>> {
        LsmAuthority::backfill_write(self, index, t0, entries, split, manifest, files)
    }
    fn backfill_merge(
        &self,
        index: nexdb_core::IndexId,
        spills: &[RunRef],
    ) -> Result<crate::table::BackfillEntries> {
        LsmAuthority::backfill_merge(self, index, spills)
    }
    fn install_backfill(
        &self,
        index: nexdb_core::IndexId,
        t0: Timestamp,
        runs: &[RunRef],
        manifest: &std::sync::Mutex<Checkpointer>,
    ) -> Result<bool> {
        LsmAuthority::install_backfill(self, index, t0, runs, manifest)
    }
    fn retire_files(&self, ids: &[FileId]) {
        LsmAuthority::retire_files(self, ids);
    }
    fn level0_runs(&self, tree: Tree) -> usize {
        LsmAuthority::level0_runs(self, tree)
    }
    fn index_upper_bytes(&self, index: nexdb_core::IndexId) -> Option<u64> {
        let root = self.load();
        let levels = root.version.get(Tree::Index(index))?;
        Some((0..LEVELS - 1).map(|l| levels.level_bytes(l)).sum())
    }
    fn corruption(&self) -> Option<Error> {
        LsmAuthority::corruption(self)
    }
    fn task_dead(&self) -> bool {
        LsmAuthority::task_dead(self)
    }
    fn mark_task_dead(&self) {
        LsmAuthority::mark_task_dead(self);
    }
    fn mark_explicit_idle(&self) {
        LsmAuthority::mark_explicit_idle(self);
    }
    fn freeze(&self, at: Timestamp) -> bool {
        LsmAuthority::freeze_at(self, at)
    }
    fn flush_step(
        &self,
        manifest: &std::sync::Mutex<Checkpointer>,
        task: bool,
    ) -> Result<FlushStep> {
        LsmAuthority::flush_step(self, manifest, task)
    }
    fn flush_oldest(&self, manifest: &std::sync::Mutex<Checkpointer>) -> Result<bool> {
        LsmAuthority::flush_oldest(self, manifest)
    }
    fn flush_retry_at(&self) -> Option<MonoTime> {
        LsmAuthority::flush_retry_at(self)
    }
    fn compact_step(
        &self,
        tree: Tree,
        manifest: &std::sync::Mutex<Checkpointer>,
        task: bool,
    ) -> Result<CompactStep> {
        LsmAuthority::compact_step(self, tree, manifest, task)
    }
    fn compaction_retry_at(&self, tree: Tree) -> Option<MonoTime> {
        LsmAuthority::compaction_retry_at(self, tree)
    }
    fn compact_all(&self, manifest: &std::sync::Mutex<Checkpointer>) -> Result<()> {
        LsmAuthority::compact_all(self, manifest)
    }
    fn memtable_merge(&self) -> Option<MemMerge> {
        LsmAuthority::memtable_merge(self)
    }
    fn install_memtable_merge(&self, merged: MemMerge) -> bool {
        LsmAuthority::install_memtable_merge(self, merged)
    }
    fn spill(
        &self,
        manifest: &std::sync::Mutex<Checkpointer>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<()> {
        LsmAuthority::spill(self, manifest, allowed)
    }
}
