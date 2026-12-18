//! Storage and checkpoint tasks, write stalls and help.
//!
//! - **One storage task per LSM table** and one engine **checkpoint task** on the executor;
//!   without an executor, `maintain()` runs one step of each and
//!   [`EngineInner::maintain_storage`] runs steps until none has work. Storage work starts only
//!   after recovery's re-persist (`LsmAuthority::start_storage`, asserted per step).
//! - A **storage step** does the first that applies: one step of the oldest frozen memtable's
//!   flush; a memtable run merge (computed outside, installed in a maintenance-priority commit
//!   section); the WAL-retention rule (ADR-0037 decision 1: freeze an active memtable once
//!   `checkpoint_wal_bytes` of WAL was appended since its first entry; no storage decision
//!   reads the clock) and the budget rule (freeze the largest active memtable while all
//!   memtables exceed half the write buffer); one step of a compaction. A table without a manifest entry and
//!   `l0_trigger` uninstalled runs requests a checkpoint, which the checkpoint task runs
//!   holding no LSM lock.
//! - **Write stall** before the commit mutex: a commit that writes an LSM table waits while
//!   the table has `max_frozen` frozen memtables, `l0_stop` level-0 runs in a tree that can be
//!   compacted, or all memtables exceed the write buffer; on [`StorageProgress`] (a condvar with
//!   a generation counter: no lost wake-up), in real-time slices of at most 10 ms re-reading the
//!   clock, until `stall_timeout` (`WriteStalled`). Without an executor the committer **helps**,
//!   bounded per call to one flush, or the steps of one compaction of the tree over `l0_stop`; a
//!   table without an entry flushes in memory, and once it has `l0_stop` uninstalled runs the
//!   helper runs a checkpoint that names them. Committers also help when the table's storage
//!   task panicked. A failed help step is waited out until `stall_timeout`; the committer helps
//!   again only after the failed job's backoff.

use std::sync::atomic::{
    AtomicBool as StdAtomicBool, AtomicI64 as StdAtomicI64, AtomicU32 as StdAtomicU32,
    AtomicU64 as StdAtomicU64,
};
use std::time::Duration;

use rizzdb_core::{Error, Result, TableId};
use rizzdb_lsm::Tree;

use crate::clock::MonoTime;
use crate::executor::Step;
use crate::lsm::{CompactStep, FlushStep, StorageView, retry_after};
use crate::table::{LsmStorage, Table};
use crate::{EngineInner, locks};
use rizzdb_sync::locks::WaitHistogram;
use rizzdb_sync::locks::ranked;
use rizzdb_sync::sync::{Condvar, Mutex};

const RELAXED: std::sync::atomic::Ordering = std::sync::atomic::Ordering::Relaxed;

/// The longest real-time slice a stalled committer sleeps before it re-reads the clock.
const STALL_SLICE: Duration = Duration::from_millis(10);

/// The storage progress generation: every flush, compaction and freeze install
/// bumps it and wakes every waiter; a waiter reads it, re-checks its condition, and sleeps
/// only while it is unchanged, so a wake-up between the check and the sleep is never lost.
#[derive(Debug, Default)]
pub(crate) struct StorageProgress {
    generation: Mutex<u64>,
    changed: Condvar,
}

impl StorageProgress {
    /// The current generation (read before checking a condition).
    pub fn generation(&self) -> u64 {
        *rizzdb_sync::sync::lock(&self.generation)
    }

    /// Advances the generation and wakes every waiter.
    pub fn bump(&self) {
        let mut g = rizzdb_sync::sync::lock(&self.generation);
        *g = g.wrapping_add(1);
        self.changed.notify_all();
    }

    /// Sleeps while the generation is still `seen`: until a bump, or at most `slice` of real
    /// time (under loom: until a bump). Returns `true` when the wait timed out without a
    /// generation bump.
    pub fn wait_unchanged(&self, seen: u64, slice: Duration) -> bool {
        let g = rizzdb_sync::sync::lock(&self.generation);
        if *g != seen {
            return false;
        }
        #[cfg(not(loom))]
        {
            let (g, res) = self
                .changed
                .wait_timeout(g, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *g == seen && res.timed_out()
        }
        #[cfg(loom)]
        {
            let _ = slice;
            drop(
                self.changed
                    .wait(g)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            false
        }
    }
}

/// Engine-wide storage counters behind [`LsmStats`].
#[derive(Debug, Default)]
pub(crate) struct StorageCounters {
    pub flushes: StdAtomicU64,
    pub flush_failures: StdAtomicU64,
    pub compactions: StdAtomicU64,
    /// Bytes of the run files installed flushes wrote (measurement: write amplification).
    pub flush_bytes: StdAtomicU64,
    /// Bytes of the run files installed compactions wrote (trivial moves write none).
    pub compaction_bytes: StdAtomicU64,
    /// Of `flush_bytes + compaction_bytes`, the bytes of row-tree runs.
    pub row_tree_bytes: StdAtomicU64,
    /// Installed compactions per kind (`CompactionKind::ALL`: `Merge`, `TrivialMove`, `Gc`,
    /// `PushDown`, `IntraL0`).
    pub compactions_by_kind: [StdAtomicU64; 5],
    /// Bytes installed compactions wrote, per input level.
    pub compaction_bytes_by_level: [StdAtomicU64; 7],
    /// Bytes installed compactions wrote, per kind.
    pub compaction_bytes_by_kind: [StdAtomicU64; 5],
    /// Installed push-downs from level 0 of idle trees (ADR-0037 rule 4).
    pub idle_push_downs: StdAtomicU64,
    /// Run bytes those push-downs wrote.
    pub idle_push_down_bytes: StdAtomicU64,
    pub run_merges: StdAtomicU64,
    pub corrupt_trees: StdAtomicU64,
    pub wal_retention_freezes: StdAtomicU64,
    pub budget_freezes: StdAtomicU64,
    /// Freezes by a checkpoint for the WAL bound alone (rule A).
    pub wal_bound_freezes: StdAtomicU64,
    pub checkpoint_requests: StdAtomicU64,
    pub task_checkpoints: StdAtomicU64,
    /// Checkpoints storage tasks ran for a dead checkpoint task.
    pub storage_task_checkpoints: StdAtomicU64,
    pub slowdowns: StdAtomicU64,
    pub slowdown_nanos: StdAtomicU64,
    pub stalls: StdAtomicU64,
    pub stall_timeouts: StdAtomicU64,
    pub stall_nanos: StdAtomicU64,
    pub stall_times: WaitHistogram,
    pub help_calls: StdAtomicU64,
    pub help_nanos: StdAtomicU64,
    pub help_times: WaitHistogram,
    /// Release builds: `Vfs` operations inside the commit section on non-WAL files
    /// (`CheckedVfs`; expected 0).
    pub section_io: std::sync::Arc<StdAtomicU64>,
    /// `Vfs::list` calls through the engine's `CheckedVfs`.
    pub vfs_lists: std::sync::Arc<StdAtomicU64>,
    /// Column blocks a columnar scan read from the file or took from the cache.
    pub column_blocks_read: StdAtomicU64,
    /// Bytes of those blocks.
    pub column_bytes_read: StdAtomicU64,
    /// Values a columnar scan decoded.
    pub column_values_decoded: StdAtomicU64,
    /// Value slots a columnar scan skipped (zone maps excluded their block).
    pub column_values_skipped: StdAtomicU64,
    /// The scan and stream counters behind [`LsmStats::scan`].
    pub scan: rizzdb_lsm::scan_stats::ScanCounters,
    /// A checkpoint was requested (an entry-less table with `l0_trigger` uninstalled runs).
    pub checkpoint_requested: StdAtomicBool,
    /// Heap bytes of every LSM table's memtables (active and frozen, corrupt tables
    /// included), updated at every root publication: the stall rule's O(1) fast check.
    pub memtable_total: StdAtomicI64,
    /// Heap bytes of every LSM table's primary and secondary `KeyLog` memtables (plus any active
    /// online-backfill sort buffer), a subset of `memtable_total`.
    pub key_log_total: StdAtomicI64,
    /// Heap bytes currently buffered in memory by active online ordered-index backfill scans.
    pub backfill_total: StdAtomicI64,
    /// Heap bytes of published `Version` run metadata across all live LSM tables.
    pub metadata_total: StdAtomicI64,
    /// Heap bytes of the engine's `ConflictTable`, mirrored on every prune/record.
    pub conflict_bytes: StdAtomicU64,
    /// Heap bytes of attached bitmap indexes, `FtsStore`, and `JsonBitmapStore`.
    pub index_bytes: StdAtomicU64,
    /// Consecutive failed checkpoints of the checkpoint task (backoff).
    pub checkpoint_failures: StdAtomicU32,
    /// The checkpoint task retries no earlier than this after a failure.
    pub checkpoint_retry_at: std::sync::Mutex<Option<MonoTime>>,
    /// Failed checkpoints of the checkpoint task (or its step in `maintain`).
    pub task_checkpoint_failures: StdAtomicU64,
    /// Checkpoints run by stalled helpers for tables with `l0_stop` uninstalled runs.
    pub help_checkpoints: StdAtomicU64,
    /// Help steps that failed and were waited out (the commit fails only at the timeout).
    pub help_failures: StdAtomicU64,
    /// The checkpoint task panicked: the storage tasks run due checkpoints instead.
    pub checkpoint_task_dead: StdAtomicBool,
    /// Cached non-delta derived index segment directory bytes (`MemoryClass::ResidentMeta`).
    pub index_meta_bytes: StdAtomicU64,
    /// Optional unified memory manager slots attached by `LsmEnv::with_engine`.
    memory_slots: std::sync::OnceLock<StorageMemorySlots>,
}

#[derive(Debug)]
struct StorageMemorySlots {
    memtable: rizzdb_core::MemorySlot,
    backfill: rizzdb_core::MemorySlot,
    metadata: rizzdb_core::MemorySlot,
    conflict: rizzdb_core::MemorySlot,
    index: rizzdb_core::MemorySlot,
}

fn signed_delta(added: usize, removed: usize) -> i64 {
    i64::try_from(added).unwrap_or(i64::MAX) - i64::try_from(removed).unwrap_or(i64::MAX)
}

impl StorageCounters {
    /// Connects these counters to the engine's unified [`rizzdb_core::MemoryManager`] and syncs
    /// any values recorded before attachment.
    pub(crate) fn attach_memory(&self, memory: &std::sync::Arc<rizzdb_core::MemoryManager>) {
        let slots = StorageMemorySlots {
            memtable: memory.slot(rizzdb_core::MemoryClass::WriteBuffer),
            backfill: memory.slot(rizzdb_core::MemoryClass::WriteBuffer),
            metadata: memory.slot(rizzdb_core::MemoryClass::ResidentMeta),
            conflict: memory.slot(rizzdb_core::MemoryClass::ResidentMeta),
            index: memory.slot(rizzdb_core::MemoryClass::ResidentMeta),
        };
        if self.memory_slots.set(slots).is_ok()
            && let Some(s) = self.memory_slots.get()
        {
            s.memtable.set(self.memtable_total());
            s.backfill.set(self.backfill_bytes());
            s.metadata.set(self.metadata_bytes());
            s.conflict.set(self.conflict_bytes());
            s.index.set(self.index_meta_bytes());
        }
    }

    /// The counters the engine's `CheckedVfs` adds to.
    pub(crate) fn vfs_counters(&self) -> crate::checked_vfs::VfsCounters {
        crate::checked_vfs::VfsCounters {
            section_io: self.section_io.clone(),
            lists: self.vfs_lists.clone(),
        }
    }

    /// Counts an installed compaction of `kind` from input `level` that wrote `bytes`.
    pub(crate) fn record_compaction(
        &self,
        kind: rizzdb_lsm::compact::CompactionKind,
        level: usize,
        bytes: u64,
    ) {
        let k = kind.index();
        self.compactions_by_kind[k].fetch_add(1, RELAXED);
        self.compaction_bytes_by_level[level.min(6)].fetch_add(bytes, RELAXED);
        self.compaction_bytes_by_kind[k].fetch_add(bytes, RELAXED);
    }

    /// A root publication replaced `removed` memtable bytes by `added`.
    pub(crate) fn memtable_delta(&self, added: usize, removed: usize) {
        self.memtable_total
            .fetch_add(signed_delta(added, removed), RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.memtable.set(self.memtable_total());
        }
    }

    /// The memtable bytes of every LSM table (the fast check's value).
    pub(crate) fn memtable_total(&self) -> u64 {
        u64::try_from(self.memtable_total.load(RELAXED)).unwrap_or(0)
    }

    /// A root publication (or backfill buffer) replaced `removed` key-log bytes by `added`.
    pub(crate) fn key_log_delta(&self, added: usize, removed: usize) {
        self.key_log_total
            .fetch_add(signed_delta(added, removed), RELAXED);
    }

    /// Total `KeyLog` memtable (and active backfill sort-buffer) bytes across the engine.
    pub(crate) fn key_log_total(&self) -> u64 {
        u64::try_from(self.key_log_total.load(RELAXED)).unwrap_or(0)
    }

    /// Updates active online-backfill sort-buffer bytes (`added` minus `removed`).
    pub(crate) fn backfill_delta(&self, added: usize, removed: usize) {
        self.backfill_total
            .fetch_add(signed_delta(added, removed), RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.backfill.set(self.backfill_bytes());
        }
    }

    /// Total active online-backfill sort-buffer bytes.
    pub(crate) fn backfill_bytes(&self) -> u64 {
        u64::try_from(self.backfill_total.load(RELAXED)).unwrap_or(0)
    }

    /// A version publication replaced `removed` run-metadata bytes by `added`.
    pub(crate) fn metadata_delta(&self, added: usize, removed: usize) {
        self.metadata_total
            .fetch_add(signed_delta(added, removed), RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.metadata.set(self.metadata_bytes());
        }
    }

    /// Total published `Version` metadata bytes across live LSM tables.
    pub(crate) fn metadata_bytes(&self) -> u64 {
        u64::try_from(self.metadata_total.load(RELAXED)).unwrap_or(0)
    }

    /// Mirrors `ConflictTable::heap_bytes()` into atomic storage counters.
    pub(crate) fn set_conflict_bytes(&self, bytes: usize) {
        let bytes = bytes as u64;
        self.conflict_bytes.store(bytes, RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.conflict.set(bytes);
        }
    }

    /// Current `ConflictTable` heap footprint in bytes.
    pub(crate) fn conflict_bytes(&self) -> u64 {
        self.conflict_bytes.load(RELAXED)
    }

    /// Updates cached total derived index footprint (`LsmStats::index_bytes`).
    pub(crate) fn set_index_bytes(&self, bytes: u64) {
        self.index_bytes.store(bytes, RELAXED);
    }

    /// Current cached total derived index footprint in bytes.
    pub(crate) fn index_bytes(&self) -> u64 {
        self.index_bytes.load(RELAXED)
    }

    /// Updates non-delta derived index segment directory bytes (`MemoryClass::ResidentMeta`).
    pub(crate) fn set_index_meta_bytes(&self, bytes: u64) {
        self.index_meta_bytes.store(bytes, RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.index.set(bytes);
        }
    }

    /// Current non-delta derived index segment directory bytes.
    pub(crate) fn index_meta_bytes(&self) -> u64 {
        self.index_meta_bytes.load(RELAXED)
    }
}

/// Engine-wide LSM storage counters (tests and measurements).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LsmStats {
    /// Flushes installed (durably or in memory).
    pub flushes: u64,
    /// Failed flush attempts (retried with backoff).
    pub flush_failures: u64,
    /// Compactions installed.
    pub compactions: u64,
    /// Bytes of the run files installed flushes wrote (write amplification).
    pub flush_bytes: u64,
    /// Bytes of the run files installed compactions wrote (trivial moves write none).
    pub compaction_bytes: u64,
    /// Of `flush_bytes + compaction_bytes`, the bytes of row-tree runs (the rest are the key
    /// tree's).
    pub row_tree_bytes: u64,
    /// Installed compactions per kind: merge, trivial move, GC rewrite, push-down, intra-L0
    /// merge (`CompactionKind::ALL`).
    pub compactions_by_kind: [u64; 5],
    /// Bytes installed compactions wrote, per input level (L0 → L1 at index 0).
    pub compaction_bytes_by_level: [u64; 7],
    /// Bytes installed compactions wrote, per kind (matching `compactions_by_kind`).
    pub compaction_bytes_by_kind: [u64; 5],
    /// Installed push-downs from level 0 of idle trees (ADR-0037 rule 4; each also counts as
    /// a push-down in `compactions_by_kind`).
    pub idle_push_downs: u64,
    /// Run bytes those push-downs wrote (the cost limit keeps them at most a quarter of the
    /// WAL appended, per tree).
    pub idle_push_down_bytes: u64,
    /// Memtable run merges installed.
    pub run_merges: u64,
    /// Trees whose compaction met corrupt data and stopped (`corrupt_trees`).
    pub corrupt_trees: u64,
    /// Freezes by the WAL-retention rule (ADR-0037 decision 1).
    pub wal_retention_freezes: u64,
    /// Freezes by the budget rule.
    pub budget_freezes: u64,
    /// Active memtables a checkpoint froze because the table held back at least
    /// `checkpoint_wal_bytes / 2` of WAL (rule A; not for the other freeze cases).
    pub wal_bound_freezes: u64,
    /// Checkpoints requested for tables without a manifest entry.
    pub checkpoint_requests: u64,
    /// Checkpoints run by the checkpoint task (or its step in `maintain`).
    pub task_checkpoints: u64,
    /// Of `task_checkpoints`, those a storage task ran because the checkpoint task is dead
    /// (`checkpoint_task_dead`).
    pub storage_task_checkpoints: u64,
    /// Failed checkpoints of the checkpoint task (retried with backoff).
    pub task_checkpoint_failures: u64,
    /// Checkpoints run by stalled helpers for tables with `l0_stop` uninstalled runs.
    pub help_checkpoints: u64,
    /// Failed help steps that were waited out.
    pub help_failures: u64,
    /// The checkpoint task panicked (the storage tasks run due checkpoints instead).
    pub checkpoint_task_dead: bool,
    /// Commits that entered the slowdown stage before the commit section (`ADR-0014`).
    pub slowdowns: u64,
    /// Total slowdown pacing time (clock seam; `ADR-0014`).
    pub slowdown_nanos: u64,
    /// Commits that stalled.
    pub stalls: u64,
    /// Stalls that ended with `WriteStalled`.
    pub stall_timeouts: u64,
    /// Total stall time (clock seam).
    pub stall_nanos: u64,
    /// Stall times per histogram bucket (`locks::bucket`).
    pub stall_histogram: [u64; locks::BUCKETS],
    /// Help calls of stalled committers (no executor).
    pub help_calls: u64,
    /// Total help time (clock seam).
    pub help_nanos: u64,
    /// Help times per histogram bucket (the help path's tail).
    pub help_histogram: [u64; locks::BUCKETS],
    /// `Vfs` operations on non-WAL files inside the commit section (release builds count
    /// them; debug builds panic). Expected 0.
    pub section_io: u64,
    /// `Vfs::list` calls the engine made, recovery's and the bootstrap's included (steady-state
    /// operation after `open`/`create` makes none).
    pub vfs_lists: u64,
    /// Column blocks columnar scans read (raw: from the cache's bytes or the file).
    pub column_blocks_read: u64,
    /// Bytes of those blocks (their length on disk).
    pub column_bytes_read: u64,
    /// Values columnar scans decoded.
    pub column_values_decoded: u64,
    /// Value slots columnar scans skipped because a zone map excluded their block.
    pub column_values_skipped: u64,
    /// Put values of entries-format row blocks decoded (lazily, on first access; a projected
    /// decode counts too), through the engine's block cache.
    pub entry_values_decoded: u64,
    /// Values of column-format blocks decoded on the point path (point reads, `multi_get`,
    /// fetches; not scan cursors, compactions or columnar scans). Today a block decodes whole:
    /// its puts × slots at its decode.
    pub point_values_decoded: u64,
    /// The table-columns scans' and batch streams' counters, summed
    /// ([`crate::capture_scan_stats`] for one query's).
    pub scan: crate::ScanStats,
    /// Run files open now, at most `LsmConfig::max_open_runs` (ADR-0043).
    pub open_run_files: usize,
    /// Configured bound on open LSM run file descriptors (`LsmConfig::max_open_runs`).
    pub max_open_runs: usize,
    /// Reopens of run files the bound had closed.
    pub run_file_reopens: u64,
    /// Run files closed to stay within the bound.
    pub run_file_evictions: u64,
    /// Heap bytes currently held across all LSM active and frozen memtables (plus any active
    /// online-backfill sort buffer).
    pub memtable_bytes: u64,
    /// Heap bytes currently held across all LSM primary/secondary `KeyLog` memtables (a subset of
    /// `memtable_bytes`, plus any active online-backfill sort buffer).
    pub key_log_bytes: u64,
    /// Configured LSM write-buffer budget across all memtables in bytes.
    pub write_buffer_bytes: u64,
    /// Effective LSM write-buffer threshold in bytes after subtracting resident non-cache overage
    /// beyond `BlockCache` capacity (floored at `memtable_bytes()`).
    pub effective_write_buffer_bytes: u64,
    /// Heap bytes currently held by the transaction `ConflictTable`.
    pub conflict_bytes: u64,
    /// Heap bytes currently held by attached bitmap indexes, `FtsStore`, and `JsonBitmapStore`.
    pub index_bytes: u64,
}

impl StorageCounters {
    fn snapshot(&self) -> LsmStats {
        LsmStats {
            flushes: self.flushes.load(RELAXED),
            flush_failures: self.flush_failures.load(RELAXED),
            compactions: self.compactions.load(RELAXED),
            flush_bytes: self.flush_bytes.load(RELAXED),
            compaction_bytes: self.compaction_bytes.load(RELAXED),
            row_tree_bytes: self.row_tree_bytes.load(RELAXED),
            compactions_by_kind: std::array::from_fn(|i| self.compactions_by_kind[i].load(RELAXED)),
            compaction_bytes_by_level: std::array::from_fn(|i| {
                self.compaction_bytes_by_level[i].load(RELAXED)
            }),
            compaction_bytes_by_kind: std::array::from_fn(|i| {
                self.compaction_bytes_by_kind[i].load(RELAXED)
            }),
            idle_push_downs: self.idle_push_downs.load(RELAXED),
            idle_push_down_bytes: self.idle_push_down_bytes.load(RELAXED),
            run_merges: self.run_merges.load(RELAXED),
            corrupt_trees: self.corrupt_trees.load(RELAXED),
            wal_retention_freezes: self.wal_retention_freezes.load(RELAXED),
            budget_freezes: self.budget_freezes.load(RELAXED),
            wal_bound_freezes: self.wal_bound_freezes.load(RELAXED),
            checkpoint_requests: self.checkpoint_requests.load(RELAXED),
            task_checkpoints: self.task_checkpoints.load(RELAXED),
            storage_task_checkpoints: self.storage_task_checkpoints.load(RELAXED),
            task_checkpoint_failures: self.task_checkpoint_failures.load(RELAXED),
            help_checkpoints: self.help_checkpoints.load(RELAXED),
            help_failures: self.help_failures.load(RELAXED),
            checkpoint_task_dead: self
                .checkpoint_task_dead
                .load(std::sync::atomic::Ordering::Acquire),
            slowdowns: self.slowdowns.load(RELAXED),
            slowdown_nanos: self.slowdown_nanos.load(RELAXED),
            stalls: self.stalls.load(RELAXED),
            stall_timeouts: self.stall_timeouts.load(RELAXED),
            stall_nanos: self.stall_nanos.load(RELAXED),
            stall_histogram: self.stall_times.counts(),
            help_calls: self.help_calls.load(RELAXED),
            help_nanos: self.help_nanos.load(RELAXED),
            help_histogram: self.help_times.counts(),
            section_io: self.section_io.load(RELAXED),
            vfs_lists: self.vfs_lists.load(RELAXED),
            column_blocks_read: self.column_blocks_read.load(RELAXED),
            column_bytes_read: self.column_bytes_read.load(RELAXED),
            column_values_decoded: self.column_values_decoded.load(RELAXED),
            column_values_skipped: self.column_values_skipped.load(RELAXED),
            // Filled from the block cache by `EngineInner::lsm_stats`.
            entry_values_decoded: 0,
            point_values_decoded: 0,
            scan: self.scan.snapshot(),
            // Filled from the open run files and config by `EngineInner::lsm_stats`.
            open_run_files: 0,
            max_open_runs: 0,
            run_file_reopens: 0,
            run_file_evictions: 0,
            memtable_bytes: self.memtable_total(),
            key_log_bytes: self.key_log_total(),
            write_buffer_bytes: 0,
            effective_write_buffer_bytes: 0,
            conflict_bytes: self.conflict_bytes(),
            index_bytes: self.index_bytes(),
        }
    }
}

/// Why a commit stalls, and whose storage work clears it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stall {
    /// The table has `max_frozen` frozen memtables.
    Frozen(TableId),
    /// A tree of the table has `l0_stop` level-0 runs.
    LevelZero(TableId, Tree),
    /// All memtables exceed the write buffer; the table holds the largest ones.
    Budget(TableId),
    /// Derived index deltas exceed the fixed `IndexDelta` share; the index holds the largest delta.
    IndexDelta(TableId, rizzdb_core::IndexId),
}

impl Stall {
    /// The table whose storage work clears the stall.
    fn table(self) -> TableId {
        match self {
            Stall::Frozen(t)
            | Stall::LevelZero(t, _)
            | Stall::Budget(t)
            | Stall::IndexDelta(t, _) => t,
        }
    }

    fn describe(self) -> String {
        match self {
            Stall::Frozen(t) => format!("table {t} has the maximum of frozen memtables"),
            Stall::LevelZero(t, tree) => {
                format!("table {t} {tree:?} tree has l0_stop level-0 runs")
            }
            Stall::Budget(t) => {
                format!("the memtables exceed the write buffer (largest: table {t})")
            }
            Stall::IndexDelta(t, idx) => {
                format!(
                    "derived index deltas exceed the index_delta share (largest: index {idx} on table {t})"
                )
            }
        }
    }
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

impl EngineInner {
    /// Effective LSM write-buffer threshold for `config` under fixed shares (`ADR-0088`).
    /// Never shrunk by usage in other memory classes; floored at `config.memtable_bytes()` so a
    /// write-buffer stall remains clearable by flushing non-empty memtables.
    pub(crate) fn effective_write_buffer_bytes(&self, config: &crate::LsmConfig) -> u64 {
        let floor = (config.memtable_bytes() as u64).min(config.write_buffer_bytes());
        self.lsm_env.memory.effective_write_buffer(
            config.cache_bytes(),
            config.write_buffer_bytes(),
            floor,
        )
    }

    /// Refreshes cached derived index counters (total for `LsmStats::index_bytes`, non-delta
    /// segment directories for `MemoryClass::ResidentMeta`) and reconciles `RowCache` and
    /// `BlockCache` capacities against the fixed `Cache` share (`ADR-0088`). Must run outside
    /// `CommitSection`.
    pub(crate) fn reconcile_memory_budget(&self) {
        debug_assert!(
            !rizzdb_sync::locks::in_commit_section(),
            "reconcile_memory_budget must run outside CommitSection"
        );
        let idx_bytes = self
            .bitmap_segments
            .memory_bytes()
            .saturating_add(self.fts.cached_memory_bytes())
            .saturating_add(self.json_bitmaps.cached_memory_bytes());
        self.lsm_env.counters.set_index_bytes(idx_bytes);
        self.lsm_env
            .counters
            .set_index_meta_bytes(self.fts.segment_metadata_bytes());
        self.lsm_env.reconcile_caches();
    }

    /// Returns `(index_id, table_id, delta_bytes)` for the live non-building derived index holding
    /// the largest non-empty in-memory delta across bitmap, JSON bitmap, and FTS stores.
    fn largest_index_delta(&self) -> Option<(rizzdb_core::IndexId, TableId, u64)> {
        let skip_locked_io = self.close.is_held_here();
        let candidates = [
            self.bitmap_segments.largest_delta_index(skip_locked_io),
            self.json_bitmaps.largest_delta_index(skip_locked_io),
            self.fts.largest_delta_index(skip_locked_io),
        ];
        candidates
            .into_iter()
            .flatten()
            .max_by_key(|&(idx, _, bytes)| (bytes, std::cmp::Reverse(idx)))
    }

    /// Freezes the active delta of derived index `idx` into `frozen` when nothing is frozen yet.
    fn freeze_index_delta(&self, idx: rizzdb_core::IndexId) -> bool {
        self.bitmap_segments.freeze_active_for_budget(idx)
            || self.json_bitmaps.freeze_active_for_budget(idx)
            || self.fts.freeze_active_for_budget(idx)
    }

    /// The engine's unified memory manager shared across storage, transactions, recovery, and
    /// query pools.
    #[must_use]
    pub fn memory_manager(&self) -> std::sync::Arc<rizzdb_core::MemoryManager> {
        std::sync::Arc::clone(&self.lsm_env.memory)
    }

    /// Bytes currently held by the engine-wide shared primary-key row cache (`ADR-0014`).
    #[doc(hidden)]
    pub fn row_cache_used_bytes(&self) -> u64 {
        self.lsm_env.row_cache.used_bytes()
    }

    /// Current effective capacity in bytes of the engine-wide shared primary-key row cache.
    #[doc(hidden)]
    pub fn row_cache_effective_capacity(&self) -> u64 {
        self.lsm_env.row_cache.effective_capacity()
    }

    /// The background storage of every table that has one (one store read hold, released on
    /// return).
    pub(crate) fn storage_tables(&self) -> Vec<LsmStorage> {
        self.catalog_snapshot()
            .tables
            .values()
            .filter_map(|t| t.storage().cloned())
            .collect()
    }

    /// The background storage of `table`, if it has one.
    pub(crate) fn storage_of(&self, table: TableId) -> Option<LsmStorage> {
        self.catalog_snapshot()
            .tables
            .get(&table)
            .and_then(|t| t.storage().cloned())
    }

    /// Engine-wide LSM storage counters.
    pub fn lsm_stats(&self) -> LsmStats {
        let cache = self.lsm_env.cache.stats();
        let files = self.lsm_env.files.stats();
        LsmStats {
            entry_values_decoded: cache.entry_values_decoded,
            point_values_decoded: cache.column_values_decoded,
            open_run_files: files.open,
            max_open_runs: self.config.lsm.max_open_runs,
            run_file_reopens: files.reopens,
            run_file_evictions: files.evictions,
            write_buffer_bytes: self.config.lsm.write_buffer_bytes(),
            effective_write_buffer_bytes: self.effective_write_buffer_bytes(&self.config.lsm),
            ..self.lsm_env.counters.snapshot()
        }
    }

    /// One storage step of `lsm` (a task step): `Progress` if it did work. Errors are counted
    /// by the step (flush and compaction backoff, corrupt trees) and report no progress. A
    /// storage entry point (`crate::close`): `Done` after the close, and a step in flight at
    /// the close finishes before the WAL is sealed.
    pub(crate) fn storage_step(&self, lsm: &LsmStorage) -> Step {
        self.storage_step_outcome(lsm).0
    }

    /// [`EngineInner::storage_step`], and whether it found a flush or a tree's compaction held
    /// by another holder (`Engine::settle`: that work is not done yet).
    pub(crate) fn storage_step_outcome(&self, lsm: &LsmStorage) -> (Step, bool) {
        assert!(
            lsm.storage_started(),
            "engine bug: a storage step before recovery's re-persist"
        );
        let Ok(_gate) = self.close.enter() else {
            return (Step::Done, false);
        };
        // This step sees the table's new work; a later freeze or install marks it again (and
        // wakes the task).
        lsm.take_news();
        // A failed step records its error before it returns; a step without an error clears it
        // once no flush or compaction of the table backs off and no tree is corrupt.
        let task = crate::TaskName::Storage(lsm.table());
        let (mut extra, mut busy) = (0, false);
        let step = match self.storage_step_inner(lsm, &mut extra, &mut busy) {
            Ok(progress) => {
                self.record_success(task, || {
                    lsm.corruption().is_none() && self.storage_retry_at(lsm).is_none()
                });
                if progress { Step::Progress } else { Step::Idle }
            }
            Err(e) => {
                // A concurrent step of the table (a `maintain_storage` caller, a settle) whose
                // flush or compaction succeeded after this failure cleared its backoff,
                // possibly before this record: the record is then cleared too. Every flush and
                // compaction error backs off or marks a tree corrupt; `Poisoned` (no
                // maintenance section) stays.
                let poisoned = matches!(e, Error::Poisoned);
                self.record_failure_unless(task, e, extra, || {
                    !poisoned && lsm.corruption().is_none() && self.storage_retry_at(lsm).is_none()
                });
                Step::Idle
            }
        };
        (step, busy)
    }

    /// One storage step; `extra` counts the compaction errors of further trees after the
    /// returned one, `busy` notes a flush or compaction another holder runs.
    fn storage_step_inner(
        &self,
        lsm: &LsmStorage,
        extra: &mut u32,
        busy: &mut bool,
    ) -> Result<bool> {
        let config = *lsm.config();
        // (1) One step of the oldest frozen memtable's flush. An install wakes the checkpoint
        // task (the flush's runs may be uninstalled, or its WAL released).
        match lsm.flush_step(&self.checkpoint.manifest, true)? {
            FlushStep::Nothing => {}
            FlushStep::Busy => *busy = true,
            FlushStep::Stepped => return Ok(true),
            FlushStep::Installed => {
                self.reconcile_memory_budget();
                self.wake_task(crate::StorageTask::Checkpoint);
                return Ok(true);
            }
        }
        // (2) A memtable run merge: computed outside every lock, installed with maintenance
        // priority (O(runs)).
        if let Some(merged) = lsm.memtable_merge() {
            let Some(_section) = self.maintenance_section() else {
                return Err(Error::Poisoned);
            };
            if lsm.install_memtable_merge(merged) {
                return Ok(true);
            }
        }
        // (3) The WAL-retention rule (ADR-0037 decision 1: it bounds replay and WAL retention
        // by volume, reading no clock), then the budget rule (commit-section freezes).
        let view = lsm.storage_view();
        let appended = self.commit.wal_appended.load(RELAXED);
        if view
            .active_wal_from
            .is_some_and(|from| appended.saturating_sub(from) >= config.checkpoint_wal_bytes)
            && self.freeze_step(lsm)
        {
            self.lsm_env
                .counters
                .wal_retention_freezes
                .fetch_add(1, RELAXED);
            return Ok(true);
        }
        // The budget rule compares the **active** memtables (plus any active online-backfill sort
        // buffer) with half the effective write buffer (counting frozen bytes would make a slow
        // flush freeze tiny active memtables in a busy loop); frozen bytes count only for the
        // stall. A candidate smaller than a quarter memtable is frozen only while nothing is
        // frozen anywhere (else the frozen flushes free the memory first).
        let effective_wb = self.effective_write_buffer_bytes(&config);
        if view.active_bytes > 0
            && !view.corrupt
            && self.lsm_env.counters.memtable_total() > effective_wb / 2
        {
            let tables = self.storage_tables();
            let views: Vec<(TableId, StorageView)> = tables
                .iter()
                .map(|t| (t.table(), t.storage_view()))
                .filter(|(_, v)| !v.corrupt)
                .collect();
            let active: u64 = views.iter().map(|(_, v)| v.active_bytes as u64).sum();
            let frozen: u64 = views
                .iter()
                .map(|(_, v)| (v.memtable_bytes - v.active_bytes) as u64)
                .sum();
            let backfill = self.lsm_env.counters.backfill_bytes();
            let largest_active = views
                .iter()
                .max_by_key(|(id, v)| (v.active_bytes, std::cmp::Reverse(*id)))
                .map(|(id, _)| *id);
            let largest_total = views
                .iter()
                .filter(|(_, v)| v.memtable_bytes > 0)
                .max_by_key(|(id, v)| (v.memtable_bytes, std::cmp::Reverse(*id)))
                .map(|(id, _)| *id);
            let big_enough = view.active_bytes.saturating_mul(4) >= config.memtable_bytes();
            let proactive_due = active.saturating_add(backfill) > effective_wb / 2
                && largest_active == Some(lsm.table())
                && (big_enough || frozen == 0);
            let stall_due = active.saturating_add(frozen).saturating_add(backfill) > effective_wb
                && view.frozen == 0
                && largest_total == Some(lsm.table());
            if (proactive_due || stall_due) && self.freeze_step(lsm) {
                self.lsm_env.counters.budget_freezes.fetch_add(1, RELAXED);
                return Ok(true);
            }
        }
        // A table without an entry names its runs only at a checkpoint: request one once it
        // has `l0_trigger` uninstalled runs (run by the checkpoint task, no LSM lock held).
        // Also covers any table with `l0_trigger` uninstalled runs (an entry's flushes stay
        // uninstalled while its definition is not durable), and a table whose definition is
        // not durable yet.
        if (view.uninstalled >= config.l0_trigger.max(1) || view.schema_pending)
            && !self
                .lsm_env
                .counters
                .checkpoint_requested
                .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            self.lsm_env
                .counters
                .checkpoint_requests
                .fetch_add(1, RELAXED);
            self.wake_task(crate::StorageTask::Checkpoint);
        }
        // A dead checkpoint task (it panicked; agent code review of item 7): the storage task
        // runs the due checkpoint itself (no LSM lock held here), so entry-less tables still
        // get their runs named and the WAL released.
        if self
            .lsm_env
            .counters
            .checkpoint_task_dead
            .load(std::sync::atomic::Ordering::Acquire)
            && self.tasks.executor.is_some()
            && self.checkpoint_step_inner(false) == Step::Progress
        {
            self.lsm_env
                .counters
                .storage_task_checkpoints
                .fetch_add(1, RELAXED);
            return Ok(true);
        }
        // (4) One step of a compaction, prioritizing stalled and slowdown trees by L0 run count
        // ahead of deep compactions on lower-pressure trees (`ADR-0014`).
        let mut first_error = None;
        for tree in lsm.compaction_trees() {
            match lsm.compact_step(tree, &self.checkpoint.manifest, true) {
                Ok(CompactStep::Nothing) => {}
                Ok(CompactStep::Busy) => *busy = true,
                Ok(CompactStep::Finished(_)) => {
                    self.reconcile_memory_budget();
                    return Ok(true);
                }
                Ok(_) => return Ok(true),
                Err(e) => {
                    if first_error.is_some() {
                        *extra += 1;
                    } else {
                        first_error = Some(e);
                    }
                }
            }
        }
        first_error.map_or(Ok(false), Err)
    }

    /// A commit-section freeze of `lsm`'s active memtable (maintenance priority).
    fn freeze_step(&self, lsm: &LsmStorage) -> bool {
        let Some(section) = self.maintenance_section() else {
            return false;
        };
        // Drained: every sequenced commit is published and applied (P6, P7).
        lsm.freeze_at(self.drained_visible_ts(&section))
    }

    /// Whether more WAL bytes were appended since the last capture than
    /// `checkpoint_wal_bytes` (the checkpoint task's volume rule).
    pub(crate) fn checkpoint_volume_due(&self) -> bool {
        let appended = self.commit.wal_appended.load(RELAXED);
        let mark = self.checkpoint.checkpoint_wal_mark.load(RELAXED);
        appended.saturating_sub(mark) > self.config.lsm.checkpoint_wal_bytes
    }

    /// When the table's storage task retries a failed flush or compaction (the earliest
    /// backoff end), if one is backing off.
    pub(crate) fn storage_retry_at(&self, lsm: &LsmStorage) -> Option<MonoTime> {
        let trees = lsm.trees();
        std::iter::once(lsm.flush_retry_at())
            .chain(trees.into_iter().map(|t| lsm.compaction_retry_at(t)))
            .flatten()
            .min()
    }

    /// When the checkpoint task retries a failed checkpoint, if it is backing off.
    pub(crate) fn checkpoint_retry_at(&self) -> Option<MonoTime> {
        *self
            .lsm_env
            .counters
            .checkpoint_retry_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the checkpoint task has work: a requested checkpoint or more WAL bytes
    /// appended since the last capture than `checkpoint_wal_bytes` (ADR-0018).
    fn checkpoint_due(&self) -> bool {
        self.lsm_env
            .counters
            .checkpoint_requested
            .load(std::sync::atomic::Ordering::Acquire)
            || self.checkpoint_volume_due()
    }

    /// One step of the checkpoint task: a checkpoint if one is due.
    /// After a failure it backs off `rebuild_backoff × 2^(k−1)` (clock seam), keeping a request
    /// pending. A checkpoint entry point (`crate::close`): `Done` after the close.
    pub(crate) fn checkpoint_step(&self) -> Step {
        self.checkpoint_step_inner(true)
    }

    fn checkpoint_step_inner(&self, blocking: bool) -> Step {
        // Reap dropped tables before entering `CloseState::gate` (and before acquiring
        // `checkpoint_run`) so `remove_storage_task -> task.stop()` can never deadlock with
        // `Engine::close()` or another worker contending on `checkpoint_run`.
        if blocking
            && !self.close.is_held_here()
            && !self.close.is_closed()
            && self.checkpoint_due()
        {
            self.reap_dropped_tables();
        }
        let Ok(_gate) = self.close.enter() else {
            return Step::Done;
        };
        if self.tasks.executor.is_none() {
            let version_horizon = rizzdb_core::Timestamp::new(
                self.snapshots
                    .version_horizon
                    .load(std::sync::atomic::Ordering::Acquire),
            );
            let bm_did = self
                .bitmap_segments
                .maintain_step(
                    self.vfs.as_ref(),
                    &self.checkpoint.manifest,
                    &self.lsm_env,
                    version_horizon,
                )
                .unwrap_or(false);
            let jbm_did = self
                .json_bitmaps
                .maintain_step(
                    self.vfs.as_ref(),
                    &self.checkpoint.manifest,
                    &self.lsm_env,
                    version_horizon,
                )
                .unwrap_or(false);
            let fts_did = self
                .fts
                .maintain_step(
                    self.vfs.as_ref(),
                    &self.checkpoint.manifest,
                    &self.lsm_env,
                    version_horizon,
                )
                .unwrap_or(false);
            if bm_did || jbm_did || fts_did {
                self.reconcile_memory_budget();
                return Step::Progress;
            }
        }
        if !self.checkpoint_due() {
            return Step::Idle;
        }
        let counters = &self.lsm_env.counters;
        let now = self.config.clock.now();
        {
            let retry = counters
                .checkpoint_retry_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if retry.is_some_and(|at| now < at) {
                return Step::Idle;
            }
        }
        let requested = counters
            .checkpoint_requested
            .swap(false, std::sync::atomic::Ordering::AcqRel);
        #[cfg(feature = "testing")]
        self.run_checkpoint_step_probe();
        // The checkpoint runs, and a failed run restores the WAL mark
        // (`checkpoint_holding_run`), under the checkpoint-run mutex, so a checkpoint that ran
        // before this step took it is never undone by the restore (the rank `checkpoint()`
        // takes it at, inside the close gate as before).
        let (_rank, _run) = if blocking {
            let rank = ranked(locks::rank::CHECKPOINT_RUN);
            let run = self
                .checkpoint
                .checkpoint_run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (rank, run)
        } else {
            let run = match self.checkpoint.checkpoint_run.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if requested {
                        counters
                            .checkpoint_requested
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                    return Step::Idle;
                }
            };
            (ranked(locks::rank::CHECKPOINT_RUN), run)
        };
        // A checkpoint that ran before this step took the mutex moved the WAL mark; the volume
        // rule is evaluated again under it.
        if !requested && !self.checkpoint_due() {
            return Step::Idle;
        }
        // The outcome is recorded under the checkpoint-run mutex, so a failure is never
        // recorded after a later checkpoint's success cleared the record
        // (`checkpoint_holding_run` clears it, and the backoff, on every successful run); the
        // event is sent with the mutex released.
        let (result, recovered) =
            self.checkpoint_holding_run(crate::checkpoint_capture::CheckpointKind::Plain);
        let ok = result.is_ok();
        let (step, event) = match result {
            Ok(()) => {
                counters.task_checkpoints.fetch_add(1, RELAXED);
                (Step::Progress, recovered)
            }
            Err(e) => {
                counters.task_checkpoint_failures.fetch_add(1, RELAXED);
                // The failed run restored the WAL mark: the volume rule stays due (retried
                // after the backoff).
                if requested {
                    counters
                        .checkpoint_requested
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                let failures = counters.checkpoint_failures.fetch_add(1, RELAXED) + 1;
                *counters
                    .checkpoint_retry_at
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(retry_after(
                    self.config.clock.now(),
                    self.config.rebuild_backoff,
                    failures,
                ));
                (
                    Step::Idle,
                    Some(self.note_failure(crate::TaskName::Checkpoint, e, 0)),
                )
            }
        };
        drop(_run);
        drop(_rank);
        if ok {
            self.reconcile_memory_budget();
        }
        if let Some(event) = event {
            self.send_event(&event);
        }
        step
    }

    /// Without an executor: storage steps of every LSM table, and checkpoint steps, until none
    /// has work. Returns whether any did. A maintenance entry point: `false` after the close.
    pub fn maintain_storage(&self) -> bool {
        if !self.close.is_held_here() && !self.close.is_closed() {
            self.reap_dropped_tables();
        }
        let any = {
            let Ok(_gate) = self.close.enter() else {
                return false;
            };
            // Preallocate the next WAL segment, as the background task would.
            let mut any = self.wal_spare_step();
            loop {
                let mut progress = false;
                for lsm in self.storage_tables() {
                    while self.storage_step(&lsm) == Step::Progress {
                        progress = true;
                    }
                }
                let version_horizon = rizzdb_core::Timestamp::new(
                    self.snapshots
                        .version_horizon
                        .load(std::sync::atomic::Ordering::Acquire),
                );
                if let Ok(true) = self.bitmap_segments.maintain_step(
                    self.vfs.as_ref(),
                    &self.checkpoint.manifest,
                    &self.lsm_env,
                    version_horizon,
                ) {
                    progress = true;
                }
                if let Ok(true) = self.json_bitmaps.maintain_step(
                    self.vfs.as_ref(),
                    &self.checkpoint.manifest,
                    &self.lsm_env,
                    version_horizon,
                ) {
                    progress = true;
                }
                if self.has_storage_tables() && self.checkpoint_step() == Step::Progress {
                    progress = true;
                }
                if !progress {
                    break;
                }
                any = true;
            }
            any
        };
        if !self.close.is_held_here() && !self.close.is_closed() {
            self.reap_dropped_tables();
        }
        any
    }

    /// Storage steps of `table` until none has work. Returns whether any did (`false` after
    /// the close).
    pub fn maintain_storage_for(&self, table: TableId) -> bool {
        let Ok(_gate) = self.close.enter() else {
            return false;
        };
        let Some(lsm) = self.storage_of(table) else {
            return false;
        };
        let mut any = false;
        while self.storage_step(&lsm) == Step::Progress {
            any = true;
        }
        any
    }

    /// Whether the storage task of `table` died (it panicked).
    fn storage_task_dead_for(&self, table: TableId) -> bool {
        self.storage_of(table).is_some_and(|l| l.task_dead())
    }

    /// Whether the background task that clears `stall` died (it panicked).
    fn storage_task_dead(&self, stall: Stall) -> bool {
        match stall {
            Stall::IndexDelta(_, idx) => {
                self.background_error(crate::TaskName::Index(idx)).is_some()
            }
            _ => self.storage_task_dead_for(stall.table()),
        }
    }

    /// Wakes the background task responsible for clearing `stall` (and freezes the largest active
    /// index delta for `Stall::IndexDelta` so the index task immediately flushes it).
    fn wake_stall_target(&self, stall: Stall) {
        match stall {
            Stall::IndexDelta(_, idx) => {
                let _ = self.freeze_index_delta(idx);
                self.wake_rep_to_look(crate::repr::RepId::Index(idx));
            }
            _ => self.wake_task(crate::StorageTask::Table(stall.table())),
        }
    }

    /// Whether some table has background storage (an LSM table).
    pub(crate) fn has_storage_tables(&self) -> bool {
        self.catalog_snapshot()
            .tables
            .values()
            .any(|t| t.storage().is_some())
    }

    /// Proportional slowdown rule before a full write stall (`ADR-0014`, `ADR-0088`): returns the
    /// target slowdown cause (reusing `Stall` variants for the clearing table/tree/index) and a
    /// proportional pacing delay in `(0, slowdown_max_delay]` (or `Duration::ZERO` when
    /// `slowdown_max_delay` is zero). Evaluated only when `stall_of(lsm)` is `None`.
    fn slowdown_of(&self, lsm: &LsmStorage) -> Option<(Stall, Duration)> {
        let config = lsm.config();
        let view = lsm.storage_view();
        if view.corrupt {
            return None;
        }
        let max_ns = nanos(config.slowdown_max_delay);
        let scale = |num: u64, den: u64| -> Duration {
            if max_ns == 0 || num == 0 {
                return Duration::ZERO;
            }
            let den = den.max(1);
            let ns = ((u128::from(max_ns) * u128::from(num.min(den))).div_ceil(u128::from(den)))
                .min(u128::from(max_ns)) as u64;
            Duration::from_nanos(ns.max(1))
        };
        let mut best: Option<(Stall, Duration)> = None;
        let mut pick = |cause: Stall, delay: Duration| {
            if best.is_none_or(|(_, d)| delay > d) {
                best = Some((cause, delay));
            }
        };

        // (a) Frozen memtable approaching `max_frozen`: `frozen + 1 == max_frozen` (when
        // `max_frozen >= 2`) and the active memtable is at least half full.
        let max_frozen = config.max_frozen.max(1);
        let mem_target = config.memtable_bytes().max(2);
        let half_mem = mem_target / 2;
        if max_frozen >= 2 && view.frozen + 1 == max_frozen && view.active_bytes >= half_mem {
            let num = (view.active_bytes - half_mem).saturating_add(1) as u64;
            let den = (mem_target - half_mem).max(1) as u64;
            pick(Stall::Frozen(lsm.table()), scale(num, den));
        }

        // (b) Compactable tree with L0 runs in `[effective_l0_slowdown, l0_stop)`.
        if view.compactable
            && let (Some((tree, l0)), Some(slowdown_at)) =
                (view.l0_slowdown, config.effective_l0_slowdown())
        {
            let stop = config.l0_stop.max(1);
            let num = l0.saturating_sub(slowdown_at).saturating_add(1) as u64;
            let den = stop.saturating_sub(slowdown_at).max(1) as u64;
            pick(Stall::LevelZero(lsm.table(), tree), scale(num, den));
        }

        // (c) Engine-wide memtable + backfill bytes in `(3/4 * effective_wb, effective_wb]`.
        let effective_wb = self.effective_write_buffer_bytes(config);
        let wb_trigger = effective_wb.saturating_mul(3) / 4;
        if self.lsm_env.counters.memtable_total() > wb_trigger {
            let tables = self.storage_tables();
            let mut total = 0u64;
            let mut largest: Option<(usize, TableId)> = None;
            for t in &tables {
                let v = t.storage_view();
                if v.corrupt {
                    continue;
                }
                total += v.memtable_bytes as u64;
                if v.memtable_bytes > 0 && largest.is_none_or(|(b, _)| v.memtable_bytes > b) {
                    largest = Some((v.memtable_bytes, t.table()));
                }
            }
            let combined = total.saturating_add(self.lsm_env.counters.backfill_bytes());
            if total > 0
                && combined > wb_trigger
                && let Some((_, target)) = largest
            {
                let num = combined - wb_trigger;
                let den = effective_wb.saturating_sub(wb_trigger).max(1);
                pick(Stall::Budget(target), scale(num, den));
            }
        }

        // (d) Engine-wide derived index deltas in `(3/4 * index_delta_share, index_delta_share]`.
        let idx_share = self
            .lsm_env
            .memory
            .share(rizzdb_core::MemoryClass::IndexDelta);
        if idx_share != u64::MAX && idx_share > 0 {
            let idx_used = self
                .lsm_env
                .memory
                .used(rizzdb_core::MemoryClass::IndexDelta);
            let idx_trigger = idx_share.saturating_mul(3) / 4;
            if idx_used > idx_trigger
                && let Some((idx, tbl, _)) = self.largest_index_delta()
            {
                let num = idx_used - idx_trigger;
                let den = idx_share.saturating_sub(idx_trigger).max(1);
                pick(Stall::IndexDelta(tbl, idx), scale(num, den));
            }
        }

        best
    }

    /// The stall rule for a commit writing `lsm`; corrupt tables are excluded from the global
    /// rule.
    fn stall_of(&self, lsm: &LsmStorage) -> Option<Stall> {
        let config = lsm.config();
        let view = lsm.storage_view();
        if view.corrupt {
            return None; // `admit_write` failed it already
        }
        if view.frozen >= config.max_frozen.max(1) {
            return Some(Stall::Frozen(lsm.table()));
        }
        // Only a tree a compaction can reduce stalls by its level 0: a table without an entry
        // (or with uninstalled runs) does not stall on them; a checkpoint names them (the
        // checkpoint task's, or without an executor a helper's at `l0_stop` uninstalled runs,
        // ADR-0014 amendment 12).
        if view.compactable
            && let Some(tree) = view.l0_full
        {
            return Some(Stall::LevelZero(lsm.table(), tree));
        }
        // A table with an entry whose flushes stay uninstalled (a definition not durable yet)
        // stalls at `l0_stop` uninstalled runs; help clears it with a checkpoint, also without
        // an executor.
        if view.has_entry && view.uninstalled >= config.l0_stop.max(1) {
            return Some(Stall::LevelZero(lsm.table(), Tree::Rows));
        }
        // O(1) fast check: the engine-wide counter includes corrupt tables and active backfill
        // sort buffers, so it is at least the rule's total; only above the fixed write buffer
        // share are the tables scanned (to exclude corrupt ones and pick the largest non-empty
        // table).
        let effective_wb = self.effective_write_buffer_bytes(config);
        if self.lsm_env.counters.memtable_total() > effective_wb {
            let tables = self.storage_tables();
            let mut total = 0u64;
            let mut largest: Option<(usize, TableId)> = None;
            for t in &tables {
                let v = t.storage_view();
                if v.corrupt {
                    continue;
                }
                total += v.memtable_bytes as u64;
                if v.memtable_bytes > 0 && largest.is_none_or(|(b, _)| v.memtable_bytes > b) {
                    largest = Some((v.memtable_bytes, t.table()));
                }
            }
            let backfill = self.lsm_env.counters.backfill_bytes();
            if total > 0 && total.saturating_add(backfill) > effective_wb {
                return largest.map(|(_, id)| Stall::Budget(id));
            }
        }
        // Fixed `IndexDelta` share enforcement (`ADR-0088`): when aggregate bitmap/JSON/FTS
        // deltas exceed their share, stall writers until the largest delta flushes.
        let idx_share = self
            .lsm_env
            .memory
            .share(rizzdb_core::MemoryClass::IndexDelta);
        if idx_share != u64::MAX
            && self
                .lsm_env
                .memory
                .used(rizzdb_core::MemoryClass::IndexDelta)
                > idx_share
            && let Some((idx, tbl, _)) = self.largest_index_delta()
        {
            return Some(Stall::IndexDelta(tbl, idx));
        }
        None
    }

    /// The write slowdown, stall, and help of `Txn::prepare` for a commit writing `table` (before
    /// the commit mutex): paces proportionally in the slowdown stage (`ADR-0014`, `ADR-0088`), or
    /// waits once a full stall rule holds until it clears. Nothing for a table without background
    /// storage.
    ///
    /// # Errors
    ///
    /// `WriteStalled` after `stall_timeout` (clock seam; its reason names the last failed help
    /// step's error, such as a flush's `Io`, which is waited out until then),
    /// `StorageCorrupted` if the table's tree became corrupt meanwhile, `Poisoned` at once if
    /// the engine is poisoned, `Closed` once the engine is closed (checked before every help
    /// step and every wait, so no help runs after the close); nothing is written.
    pub(crate) fn admit_storage(&self, table: &Table) -> Result<()> {
        let Some(lsm) = table.storage() else {
            return Ok(());
        };
        let table = table.id;
        if self.stall_of(lsm).is_none() {
            if let Some((slowdown, delay)) = self.slowdown_of(lsm) {
                let clock = &self.config.clock;
                let started = clock.now();
                let counters = &self.lsm_env.counters;
                counters
                    .slowdowns
                    .fetch_add(1, std::sync::atomic::Ordering::Release);
                if !self.storage_task_dead(slowdown) {
                    self.wake_stall_target(slowdown);
                }
                let concurrent_bg = self
                    .tasks
                    .executor
                    .as_deref()
                    .is_some_and(|e| e.concurrent_workers() > 0)
                    && !self.storage_task_dead(slowdown);
                if concurrent_bg
                    && !delay.is_zero()
                    && self
                        .try_help_retry_at(slowdown)
                        .is_none_or(|at| started >= at)
                {
                    let deadline = started.saturating_add(delay);
                    let progress = &self.lsm_env.progress;
                    loop {
                        let seen = progress.generation();
                        if self.stall_of(lsm).is_some()
                            || self.slowdown_of(lsm).is_none()
                            || self.poisoned()
                            || self.close.is_closed()
                        {
                            break;
                        }
                        let now = clock.now();
                        if now >= deadline {
                            break;
                        }
                        let slice = clock.before_wait(deadline.saturating_since(now));
                        if slice.is_zero() {
                            continue;
                        }
                        let timed_out = progress.wait_unchanged(seen, slice);
                        if timed_out && progress.generation() == seen && clock.now() == now {
                            // Under `SimClock` when neither storage progress nor a clock advance
                            // occurred during the full real-time wait, do not block indefinitely
                            // waiting for simulated time with no driver.
                            break;
                        }
                    }
                    let elapsed = clock.now().saturating_since(started);
                    counters.slowdown_nanos.fetch_add(nanos(elapsed), RELAXED);
                }
            }
            if self.stall_of(lsm).is_none() {
                return Ok(());
            }
        }
        let clock = self.config.clock.clone();
        let started = clock.now();
        let counters = &self.lsm_env.counters;
        counters
            .stalls
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        // A committer that waits for the tasks wakes the one that clears its stall (the budget
        // rule's freeze has no other wake point); before the commit mutex, with no lock held.
        if let Some(stall) = self.stall_of(lsm)
            && !self.storage_task_dead(stall)
        {
            self.wake_stall_target(stall);
        }
        let deadline = started.saturating_add(lsm.config().stall_timeout);
        let record = || {
            let d = clock.now().saturating_since(started);
            counters.stall_nanos.fetch_add(nanos(d), RELAXED);
            counters.stall_times.record_wait(d);
        };
        let progress = self.lsm_env.progress.clone();
        // After a failed help step, no help before the failed job's backoff ends.
        let mut help_not_before: Option<MonoTime> = None;
        // The last failed help step's error: a timeout after failed help steps names it in
        // `WriteStalled`'s reason.
        let mut help_error: Option<Error> = None;
        loop {
            let seen = progress.generation();
            let Some(stall) = self.stall_of(lsm) else {
                record();
                return Ok(());
            };
            if let Some(e) = lsm.corruption() {
                record();
                return Err(e);
            }
            // A poisoned engine fails the commit in its commit section anyway: the stalled
            // committer does not wait `stall_timeout` first (a halted device poisons the
            // engine through the WAL, while every help flush fails until the timeout).
            if self.poisoned() {
                record();
                return Err(Error::Poisoned);
            }
            // Point 2 of 3 (ADR-0039 decision 3): a stalled committer neither flushes, nor
            // compacts, nor checkpoints after the close, and no task will clear the stall any
            // more (the close wakes this wait).
            if self.close.is_closed() {
                record();
                return Err(Error::Closed);
            }
            if clock.now() >= deadline {
                record();
                counters.stall_timeouts.fetch_add(1, RELAXED);
                let mut reason = stall.describe();
                if let Some(e) = &help_error {
                    reason = format!("{reason}; last help error: {e}");
                }
                // The failing task's error is the cause (ADR-0042 decision 4).
                let cause = match stall {
                    Stall::IndexDelta(_, idx) => self
                        .background_error(crate::TaskName::Index(idx))
                        .or_else(|| self.background_error(crate::TaskName::Checkpoint)),
                    _ => self
                        .background_error(crate::TaskName::Storage(stall.table()))
                        .or_else(|| self.background_error(crate::TaskName::Checkpoint)),
                }
                .or(help_error)
                .map(Box::new);
                return Err(Error::WriteStalled {
                    table,
                    reason,
                    cause,
                });
            }
            // Without an executor, or when the stalled table's/index's task died (it
            // panicked), the committer helps.
            if (self.tasks.executor.is_none() || self.storage_task_dead(stall))
                && help_not_before.is_none_or(|t| clock.now() >= t)
            {
                help_not_before = None;
                match self.help(stall) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    // A failed help step (a flush's I/O error, retried with backoff by the
                    // next one) is waited out: the commit fails only at `stall_timeout`.
                    Err(e @ (Error::Poisoned | Error::Closed)) => {
                        record();
                        return Err(e);
                    }
                    Err(e @ Error::StorageCorrupted { .. }) => {
                        record();
                        return Err(e);
                    }
                    Err(e) => {
                        help_error = Some(e);
                        counters.help_failures.fetch_add(1, RELAXED);
                        help_not_before = Some(self.help_retry_at(stall).unwrap_or_else(|| {
                            retry_after(clock.now(), self.config.rebuild_backoff, 1)
                        }));
                    }
                }
            } else if !self.storage_task_dead(stall) {
                // `Stall::Budget` and `Stall::IndexDelta` can rotate across multiple sleeping
                // targets as each flushes; re-wake the current target before sleeping on progress.
                self.wake_stall_target(stall);
            }
            // Sleeps on progress (in slices re-reading the clock) until the stall clears,
            // the help backoff ends or the deadline passes.
            let slice = clock.before_wait(STALL_SLICE);
            if !slice.is_zero() {
                progress.wait_unchanged(seen, slice);
            }
        }
    }

    /// When the job a failed help step of `stall` ran may be retried (its backoff).
    fn help_retry_at(&self, stall: Stall) -> Option<MonoTime> {
        match stall {
            Stall::IndexDelta(_, _) => None,
            Stall::Frozen(_) | Stall::Budget(_) => self.storage_of(stall.table())?.flush_retry_at(),
            Stall::LevelZero(_, tree) => self.storage_of(stall.table())?.compaction_retry_at(tree),
        }
    }

    /// Non-blocking backoff check for slowdown pacing: never blocks behind an active background
    /// flush or compaction holding the job mutex.
    fn try_help_retry_at(&self, stall: Stall) -> Option<MonoTime> {
        match stall {
            Stall::IndexDelta(_, _) => None,
            Stall::Frozen(_) | Stall::Budget(_) => {
                self.storage_of(stall.table())?.try_flush_retry_at()
            }
            Stall::LevelZero(_, tree) => self
                .storage_of(stall.table())?
                .try_compaction_retry_at(tree),
        }
    }

    /// One bounded help call of a stalled committer without an executor: for the frozen rule
    /// one flush of the table; for the level-0 rule the steps of one compaction of that tree
    /// (until it is below `l0_stop` or the compaction finished); for the budget rule a freeze
    /// of the largest table's active memtable if it has nothing frozen, then one flush; for
    /// `Stall::IndexDelta` a freeze and flush of the largest derived index delta; then,
    /// if the table has `l0_stop` uninstalled runs and no checkpoint runs, a checkpoint
    /// (ADR-0014 amendment 12). Returns whether it did work.
    ///
    /// A storage entry point (`crate::close`): it holds the storage gate across the step (its
    /// checkpoint is nested) and releases it before the committer waits again; `Closed` after
    /// the close.
    fn help(&self, stall: Stall) -> Result<bool> {
        let _gate = self.close.enter()?;
        let counters = &self.lsm_env.counters;
        counters.help_calls.fetch_add(1, RELAXED);
        let started = self.config.clock.now();
        let mut result = self.help_inner(stall);
        // A table without an executor's checkpoints accumulates uninstalled runs (and keeps
        // its WAL) until a checkpoint names them: at `l0_stop` of them the helper runs the
        // checkpoint itself (agent code review of item 6, decided by agent judgment
        // (delegated 2026-11-02); a recorded deviation from round 3's "never a checkpoint in
        // `commit()`", at most once per `l0_stop` flushes). It is a full engine checkpoint
        // (every dirty table, full-state tables of a mixed database included). The helper
        // holds no lock here (`prepare`, before the commit mutex); it skips the checkpoint
        // while one runs (`try_checkpoint`: a commit of a checkpoint hook would otherwise
        // wait for itself); a failed checkpoint is retried at the next such help and never
        // fails the commit.
        if result.is_ok()
            && !matches!(stall, Stall::IndexDelta(_, _))
            && let Some(lsm) = self.storage_of(stall.table())
        {
            let stop = lsm.config().l0_stop.max(1);
            let needed = || lsm.storage_view().uninstalled >= stop;
            if needed()
                && let Some(checkpointed) = self.try_checkpoint(needed)
            {
                counters.help_checkpoints.fetch_add(1, RELAXED);
                if checkpointed.is_ok() {
                    result = Ok(true);
                }
            }
        }
        let d = self.config.clock.now().saturating_since(started);
        counters.help_nanos.fetch_add(nanos(d), RELAXED);
        counters.help_times.record_wait(d);
        result
    }

    fn help_inner(&self, stall: Stall) -> Result<bool> {
        match stall {
            Stall::Frozen(t) => match self.storage_of(t) {
                Some(lsm) => lsm.flush_oldest(&self.checkpoint.manifest),
                None => Ok(false),
            },
            Stall::LevelZero(t, tree) => {
                let Some(lsm) = self.storage_of(t) else {
                    return Ok(false);
                };
                let stop = lsm.config().l0_stop.max(1);
                let mut any = false;
                while lsm.level0_runs(tree) >= stop {
                    match lsm.compact_step(tree, &self.checkpoint.manifest, false)? {
                        CompactStep::Nothing | CompactStep::Busy => break,
                        CompactStep::Stepped => any = true,
                        CompactStep::Finished(_) => {
                            any = true;
                            break;
                        }
                    }
                }
                Ok(any)
            }
            Stall::Budget(t) => {
                let Some(lsm) = self.storage_of(t) else {
                    return Ok(false);
                };
                let froze = lsm.storage_view().frozen == 0 && self.freeze_step(&lsm);
                Ok(lsm.flush_oldest(&self.checkpoint.manifest)? || froze)
            }
            Stall::IndexDelta(_, idx) => {
                let froze = self.freeze_index_delta(idx);
                let stepped = self.maintain_one(crate::repr::RepId::Index(idx)) == Step::Progress;
                Ok(stepped || froze)
            }
        }
    }
}

/// Loom model 5 (review 13b-12): a stalled committer (read the generation, check the stall
/// rule, wait while the generation is unchanged) against a flush install (clear the
/// condition, bump the generation, notify): the committer always proceeds (a lost wake-up
/// is a loom deadlock). The must-fail twin checks the rule without the generation.
#[cfg(all(test, loom))]
mod loom_tests {
    #![allow(clippy::unwrap_used)]

    use super::StorageProgress;
    use rizzdb_sync::sync::{Arc, AtomicBool, Ordering};

    fn stall_wakeup(with_generation: bool) {
        loom::model(move || {
            let progress = Arc::new(StorageProgress::default());
            let stalled = Arc::new(AtomicBool::new(true));
            let (p, s) = (progress.clone(), stalled.clone());
            let flush = loom::thread::spawn(move || {
                s.store(false, Ordering::Release);
                p.bump();
            });
            loop {
                if with_generation {
                    let seen = progress.generation();
                    if !stalled.load(Ordering::Acquire) {
                        break;
                    }
                    progress.wait_unchanged(seen, std::time::Duration::MAX);
                } else {
                    if !stalled.load(Ordering::Acquire) {
                        break;
                    }
                    // The broken waiter sleeps without comparing the generation; the
                    // generation is read only as the oracle: a bump between the check and
                    // the sleep would never be signalled again (reported instead of the
                    // deadlock, which loom cannot unwind from).
                    let seen = progress.generation();
                    if !stalled.load(Ordering::Acquire) {
                        break;
                    }
                    let g = rizzdb_sync::sync::lock(&progress.generation);
                    assert_eq!(*g, seen, "lost wake-up");
                    drop(progress.changed.wait(g).unwrap());
                }
            }
            flush.join().unwrap();
        });
    }

    #[test]
    fn loom_stall_wakeup_is_never_lost() {
        stall_wakeup(true);
    }

    /// Must-fail check: without the generation the wake-up can fall between the check and
    /// the wait (a deadlock).
    #[test]
    #[should_panic(expected = "lost wake-up")]
    fn loom_stall_wakeup_is_never_lost_must_fail() {
        stall_wakeup(false);
    }
}
