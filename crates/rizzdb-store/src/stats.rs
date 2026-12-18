//! Engine-wide storage progress, atomic counters, GC stats, and [`LsmStats`] snapshots.

use std::sync::atomic::{
    AtomicBool as StdAtomicBool, AtomicI64 as StdAtomicI64, AtomicU32 as StdAtomicU32,
    AtomicU64 as StdAtomicU64,
};
use std::time::Duration;

use rizzdb_core::Timestamp;
use rizzdb_sync::clock::MonoTime;
use rizzdb_sync::locks::{self, WaitHistogram};
use rizzdb_sync::sync::{Condvar, Mutex};

const RELAXED: std::sync::atomic::Ordering = std::sync::atomic::Ordering::Relaxed;

/// Results of one GC pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcStats {
    /// The horizon used.
    pub horizon: Timestamp,
    /// Versions removed.
    pub versions_removed: usize,
    /// Rows removed entirely.
    pub rows_removed: usize,
}

/// One GC step of an authority.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneStep {
    /// What the step reclaimed.
    pub stats: GcStats,
    /// Change-list entries at or below the horizon remain (step again).
    pub more: bool,
}

/// The storage progress generation: every flush, compaction and freeze install
/// bumps it and wakes every waiter; a waiter reads it, re-checks its condition, and sleeps
/// only while it is unchanged, so a wake-up between the check and the sleep is never lost.
#[derive(Debug, Default)]
pub struct StorageProgress {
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

    /// **Loom must-fail helper:** asserts the generation has not advanced since `seen` before
    /// sleeping, demonstrating a lost wake-up when a waiter omits the generation check.
    #[cfg(loom)]
    pub fn wait_unchecked_for_test(&self, seen: u64) {
        let g = rizzdb_sync::sync::lock(&self.generation);
        assert_eq!(*g, seen, "lost wake-up");
        drop(
            self.changed
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }
}

/// Engine-wide storage counters behind [`LsmStats`].
#[derive(Debug, Default)]
pub struct StorageCounters {
    /// Flushes installed (durably or in memory).
    pub flushes: StdAtomicU64,
    /// Failed flush attempts (retried with backoff).
    pub flush_failures: StdAtomicU64,
    /// Compactions installed.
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
    /// Memtable run merges installed.
    pub run_merges: StdAtomicU64,
    /// Trees whose compaction met corrupt data and stopped.
    pub corrupt_trees: StdAtomicU64,
    /// Freezes by the WAL-retention rule.
    pub wal_retention_freezes: StdAtomicU64,
    /// Freezes by the budget rule.
    pub budget_freezes: StdAtomicU64,
    /// Freezes by a checkpoint for the WAL bound alone (rule A).
    pub wal_bound_freezes: StdAtomicU64,
    /// Checkpoints requested for tables without a manifest entry.
    pub checkpoint_requests: StdAtomicU64,
    /// Checkpoints run by the checkpoint task.
    pub task_checkpoints: StdAtomicU64,
    /// Checkpoints storage tasks ran for a dead checkpoint task.
    pub storage_task_checkpoints: StdAtomicU64,
    /// Commits that entered the slowdown stage before the commit section.
    pub slowdowns: StdAtomicU64,
    /// Total slowdown pacing time (nanoseconds).
    pub slowdown_nanos: StdAtomicU64,
    /// Commits that stalled.
    pub stalls: StdAtomicU64,
    /// Stalls that ended with `WriteStalled`.
    pub stall_timeouts: StdAtomicU64,
    /// Total stall time (nanoseconds).
    pub stall_nanos: StdAtomicU64,
    /// Stall wait-time histogram.
    pub stall_times: WaitHistogram,
    /// Help calls of stalled committers.
    pub help_calls: StdAtomicU64,
    /// Total help time (nanoseconds).
    pub help_nanos: StdAtomicU64,
    /// Help wait-time histogram.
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
    /// Optional unified memory manager slots attached by `LsmEnv::with_config`.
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
    pub fn attach_memory(&self, memory: &std::sync::Arc<rizzdb_core::MemoryManager>) {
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
    pub fn vfs_counters(&self) -> crate::checked_vfs::VfsCounters {
        crate::checked_vfs::VfsCounters {
            section_io: self.section_io.clone(),
            lists: self.vfs_lists.clone(),
        }
    }

    /// Counts an installed compaction of `kind` from input `level` that wrote `bytes`.
    pub fn record_compaction(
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
    pub fn memtable_delta(&self, added: usize, removed: usize) {
        self.memtable_total
            .fetch_add(signed_delta(added, removed), RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.memtable.set(self.memtable_total());
        }
    }

    /// The memtable bytes of every LSM table (the fast check's value).
    pub fn memtable_total(&self) -> u64 {
        u64::try_from(self.memtable_total.load(RELAXED)).unwrap_or(0)
    }

    /// A root publication (or backfill buffer) replaced `removed` key-log bytes by `added`.
    pub fn key_log_delta(&self, added: usize, removed: usize) {
        self.key_log_total
            .fetch_add(signed_delta(added, removed), RELAXED);
    }

    /// Total `KeyLog` memtable (and active backfill sort-buffer) bytes across the engine.
    pub fn key_log_total(&self) -> u64 {
        u64::try_from(self.key_log_total.load(RELAXED)).unwrap_or(0)
    }

    /// Updates active online-backfill sort-buffer bytes (`added` minus `removed`).
    pub fn backfill_delta(&self, added: usize, removed: usize) {
        self.backfill_total
            .fetch_add(signed_delta(added, removed), RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.backfill.set(self.backfill_bytes());
        }
    }

    /// Total active online-backfill sort-buffer bytes.
    pub fn backfill_bytes(&self) -> u64 {
        u64::try_from(self.backfill_total.load(RELAXED)).unwrap_or(0)
    }

    /// A version publication replaced `removed` run-metadata bytes by `added`.
    pub fn metadata_delta(&self, added: usize, removed: usize) {
        self.metadata_total
            .fetch_add(signed_delta(added, removed), RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.metadata.set(self.metadata_bytes());
        }
    }

    /// Total published `Version` metadata bytes across live LSM tables.
    pub fn metadata_bytes(&self) -> u64 {
        u64::try_from(self.metadata_total.load(RELAXED)).unwrap_or(0)
    }

    /// Mirrors `ConflictTable::heap_bytes()` into atomic storage counters.
    pub fn set_conflict_bytes(&self, bytes: usize) {
        let bytes = bytes as u64;
        self.conflict_bytes.store(bytes, RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.conflict.set(bytes);
        }
    }

    /// Current `ConflictTable` heap footprint in bytes.
    pub fn conflict_bytes(&self) -> u64 {
        self.conflict_bytes.load(RELAXED)
    }

    /// Updates cached total derived index footprint (`LsmStats::index_bytes`).
    pub fn set_index_bytes(&self, bytes: u64) {
        self.index_bytes.store(bytes, RELAXED);
    }

    /// Current cached total derived index footprint in bytes.
    pub fn index_bytes(&self) -> u64 {
        self.index_bytes.load(RELAXED)
    }

    /// Updates non-delta derived index segment directory bytes (`MemoryClass::ResidentMeta`).
    pub fn set_index_meta_bytes(&self, bytes: u64) {
        self.index_meta_bytes.store(bytes, RELAXED);
        if let Some(s) = self.memory_slots.get() {
            s.index.set(bytes);
        }
    }

    /// Current non-delta derived index segment directory bytes.
    pub fn index_meta_bytes(&self) -> u64 {
        self.index_meta_bytes.load(RELAXED)
    }

    /// Captures a consistent snapshot of all counters into [`LsmStats`].
    pub fn snapshot(&self) -> LsmStats {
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
            entry_values_decoded: 0,
            point_values_decoded: 0,
            scan: self.scan.snapshot(),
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
    /// Of `flush_bytes + compaction_bytes`, the bytes of row-tree runs (the rest are index
    /// trees).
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
    /// fetches; not scan cursors, compactions or columnar scans).
    pub point_values_decoded: u64,
    /// The table-columns scans' and batch streams' counters, summed
    /// (`rizzdb_lsm::scan_stats::capture_scan_stats` for one query's).
    pub scan: rizzdb_lsm::scan_stats::ScanStats,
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
