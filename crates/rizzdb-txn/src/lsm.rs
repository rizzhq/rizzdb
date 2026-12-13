//! The LSM authority (ADR-0014): a table's rows as a row tree (`RowId →
//! row image`) and a key tree (primary key → `RowId`), each a memtable plus levels of runs
//! (`rizzdb-lsm`), published together in one root per table.
//!
//! **Publication.** Readers load one [`LsmRoot`] (one root-cell clone) and read it without a
//! lock: the active memtable, the frozen memtables (newest first) and the [`Version`] of runs.
//! Every root publication takes the `install` mutex ([`LockClass::Lsm`]) and is an O(1) swap
//! built from the root current under it (the commit's apply and freeze, flush and compaction
//! installs); swapped-out roots are dropped after `install` is released (review 13b-9). Writer
//! order: memtable data → root → `applied` (Release) → `visible_ts`.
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

#[cfg(all(test, not(loom)))]
use std::ops::Bound;

#[cfg(all(test, not(loom)))]
use rizzdb_core::{ColumnId, Result, Row, RowId, Timestamp, Value};
use rizzdb_core::{Error, TableDef};
#[cfg(all(test, not(loom)))]
use rizzdb_log::MutationOp;
use rizzdb_log::manifest::IndexTreeState;
#[cfg(all(test, not(loom)))]
use rizzdb_log::manifest::{LsmEntry, LsmTree};
#[cfg(all(test, not(loom)))]
use rizzdb_log::{Checkpointer, Vfs};
use rizzdb_lsm::{RunHandle, Tree, Version};

#[cfg(all(test, not(loom)))]
use crate::authority::{Applied, ComponentEdit, ComponentFiles, TableComponent, lock_manifest};
#[cfg(all(test, not(loom)))]
use crate::table::{ApplySink, DurableComponent, Gc, Projection, TableProbe, TableReader};
#[cfg(doc)]
use rizzdb_base::locks::LockClass;
use rizzdb_base::locks::LockStats;
#[cfg(all(test, not(loom)))]
use rizzdb_base::locks::WORK_BOUND;
#[cfg(all(test, not(loom)))]
use rizzdb_base::sync::Ordering;
use rizzdb_base::sync::{AtomicBool, AtomicU64, Mutex};

pub(crate) mod publish;
use publish::{Publisher, Sources, Tokened};

mod apply;
mod compact;
mod config;
mod durable;
pub(crate) use durable::BulkLoadRuns;
mod env;
mod flush;
mod index_trees;
mod memtable;
mod probe;
mod read;
mod retained;
mod row_cache;

pub(crate) use compact::*;
pub use config::*;
use durable::*;
pub(crate) use env::*;
pub(crate) use flush::*;
pub(crate) use memtable::*;
pub use probe::*;
pub(crate) use read::*;
pub(crate) use retained::*;
use row_cache::{RowCache, TableRowCache};

type Handle = std::sync::Arc<RunHandle>;

/// The LSM authority of one table. `#[doc(hidden)] pub` (in a private module, so not nameable
/// outside the crate) because [`TableProbe::lsm`](crate::TableProbe::lsm) returns it
/// (ADR-0024 amendment: the probe trait it returned had this one implementor); its
/// methods are `pub(crate)`.
#[doc(hidden)]
pub struct LsmAuthority {
    /// The definition at creation or open: its id, name and primary key never change; the
    /// current slots are in `schema`.
    def: TableDef,
    /// The current schema snapshot (definition, row-tree format, memtable types);
    /// replaced by `schema_changed`, captured once by each job and by each frozen memtable.
    schema: rizzdb_base::sync::EngineMutex<std::sync::Arc<SchemaSnapshot>>,
    /// The capture timestamp of the newest installed checkpoint (its system file
    /// holds the catalog through it): a schema snapshot whose `changed_at` is at most this is
    /// durable ("Durability of a schema change").
    durable_through: AtomicU64,
    /// The current schema's `changed_at` (what `storage_view` compares with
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
    durability: rizzdb_base::sync::EngineMutex<Durability>,
    flush: rizzdb_base::sync::EngineMutex<FlushState>,
    /// Per tree, its compaction state (created at the tree's first compaction step; the
    /// registry mutex is held O(trees) to find or add one).
    compaction: rizzdb_base::sync::EngineMutex<
        std::collections::BTreeMap<
            Tree,
            std::sync::Arc<rizzdb_base::sync::EngineMutex<CompactionState>>,
        >,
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
    /// Test hook run inside `installed` between the `Version` build and the swap.
    #[cfg(feature = "testing")]
    install_hook: rizzdb_base::sync::EngineMutex<Option<InstallHook>>,
    /// Test hook run by a flush after its job finished, before its install takes the
    /// manifest mutex.
    #[cfg(feature = "testing")]
    flush_hook: rizzdb_base::sync::EngineMutex<Option<InstallHook>>,
    /// Per tree, the `StorageCorrupted` error its compaction met (review 13b-11): the tree's
    /// compaction stops and commits to the table fail fast in `admit_write`.
    corrupt: rizzdb_base::sync::EngineMutex<std::collections::BTreeMap<Tree, Error>>,
    /// ADR-0029 decision 1: the table's ordered indexes attached to its storage,
    /// with their build state (every install lists them; a leaf mutex held O(indexes)).
    index_states: rizzdb_base::sync::EngineMutex<
        std::collections::BTreeMap<rizzdb_core::IndexId, IndexTreeState>,
    >,
    /// ADR-0030 decision 4: the indexes whose completion flag is set
    /// (in the commit section; a leaf mutex, O(log indexes) per unique probe and validation).
    complete: rizzdb_base::sync::EngineMutex<
        std::collections::BTreeMap<rizzdb_core::IndexId, rizzdb_core::Timestamp>,
    >,
    any_corrupt: AtomicBool,
    /// ADR-0037 rule 4: per tree, the WAL append counter at its last run-writing
    /// flush install (absent: 0, the open's start); with the traffic flag, the idle mark. A
    /// write into a memtable needs no mark of its own: while its entry is in a memtable the
    /// traffic flag is set, and the flush that takes it out sets a later mark. In memory, so
    /// it resets at open. A leaf mutex.
    flush_marks: rizzdb_base::sync::EngineMutex<IdleMarks>,
    /// The table's storage task panicked (agent code review of item 6): stalled committers
    /// help as if there were no executor.
    task_dead: AtomicBool,
    /// New storage work since the storage task's last step (a frozen
    /// memtable, an installed flush, compaction or backfill); set under the table's locks,
    /// taken by whoever then wakes the task with no lock held.
    storage_news: AtomicBool,
    /// Per-table view into the engine-wide shared primary-key row cache (`ADR-0014`).
    row_cache: TableRowCache,
    /// Even/odd generation bracket around `apply` / `schema_changed` guarding cache
    /// miss population against concurrent writes.
    write_gen: AtomicU64,
}

fn std_lock<T>(
    m: &rizzdb_base::sync::EngineMutex<T>,
) -> rizzdb_base::sync::EngineMutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Drop for LsmAuthority {
    fn drop(&mut self) {
        self.row_cache.clear();
        let root = self.load();
        let bytes = root.mem.bytes + root.frozen.iter().map(|f| f.mem.bytes).sum::<usize>();
        let key_bytes =
            root.mem.key_bytes + root.frozen.iter().map(|f| f.mem.key_bytes).sum::<usize>();
        let meta_bytes = root.version.metadata_bytes();
        if bytes > 0 {
            self.env.counters.memtable_delta(0, bytes);
        }
        if key_bytes > 0 {
            self.env.counters.key_log_delta(0, key_bytes);
        }
        if meta_bytes > 0 {
            self.env.counters.metadata_delta(0, meta_bytes);
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests;
