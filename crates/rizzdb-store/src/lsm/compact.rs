//! The per-tree compaction mutexes: picking, stepping and installing compactions.

use rizzdb_core::FxSet;

use rizzdb_core::{Error, Result, Timestamp};
use rizzdb_log::files::FileId;
use rizzdb_lsm::{Compaction, CompactionConfig, CompactionKind, LEVELS, Origin, Picker, Tree};

use crate::authority::{ComponentEdit, ManifestMutex, TableComponent, lock_manifest};
use rizzdb_sync::clock::MonoTime;
use rizzdb_sync::locks::rank;
use rizzdb_sync::sync::Ordering;

use super::{LsmAuthority, entry_tree, retry_after};

#[derive(Debug)]
struct ActiveCompaction {
    job: Compaction,
    _guard: rizzdb_core::MemoryGuard,
    _consumer: rizzdb_core::ConsumerGuard,
}

/// One tree's compaction state (behind its mutex; review 13b-2.5).
#[derive(Debug)]
pub(super) struct CompactionState {
    picker: Picker,
    job: Option<ActiveCompaction>,
    /// docs/internals/storage-and-wal.md: the WAL append counter at this tree's last idle push-down
    /// from level 0 (0, the open's start, before the first): the cost limit's mark. In memory.
    idle_push_at: u64,
    /// Consecutive failed attempts (not `StorageCorrupted`, which stops the tree).
    failures: u32,
    retry_at: MonoTime,
    retire: rizzdb_log::checkpoint::RetireQueue,
}

impl CompactionState {
    fn new(retire: rizzdb_log::checkpoint::RetireQueue) -> Self {
        Self {
            picker: Picker::default(),
            job: None,
            idle_push_at: 0,
            failures: 0,
            retry_at: MonoTime::default(),
            retire,
        }
    }
}

impl Drop for CompactionState {
    fn drop(&mut self) {
        if let Some(mut active) = self.job.take() {
            self.retire.retire_all(
                active
                    .job
                    .take_files()
                    .into_iter()
                    .map(|id| (id, rizzdb_log::files::FileKind::Run)),
            );
        }
    }
}

/// What one compaction step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactStep {
    /// Nothing to compact (or waiting: no entry, uninstalled runs, backoff, corrupt tree).
    Nothing,
    /// A task step (`Engine::settle`) found the tree's compaction mutex held by
    /// another holder, who runs its compaction.
    Busy,
    /// One bounded step.
    Stepped,
    /// The compaction finished: installed (`true`), or stale and retired.
    Finished(bool),
}

impl LsmAuthority {
    /// The shallow and the deep group bounds.
    pub(super) fn group_bounds(&self) -> [rizzdb_lsm::group::GroupBounds; 2] {
        let c = &self.config;
        // With a block cache, a group is at most a quarter of a cache shard (and never
        // below the shallow bound), so its chunks are cached whatever the memory budget
        // (docs/internals/storage-and-wal.md, amendment of 2026-12-05).
        let fits = match c.block_cache_bytes() {
            0 => usize::MAX,
            bytes => usize::try_from(bytes / rizzdb_lsm::cache::SHARDS as u64 / 4)
                .unwrap_or(usize::MAX)
                .max(c.group_bytes[0]),
        };
        std::array::from_fn(|k| {
            let gb = c.group_bytes[k].min(fits).max(1);
            rizzdb_lsm::group::GroupBounds {
                group_entries: c.group_entries[k].max(1),
                group_bytes: gb,
                max_group_entries: c.max_group_entries,
                max_group_bytes: c.max_group_bytes.max(gb),
            }
        })
    }

    /// A compaction of `plan` with this table's settings: row-tree outputs in its block format.
    ///
    /// Registers an active `MaintenanceRecovery` consumer so `cluster_bytes` scales dynamically to
    /// `fair_budget` (`ADR-0113`). Returns `Ok(None)` when a background task yields to peer
    /// maintenance jobs holding the `MaintenanceRecovery` share.
    fn try_compaction(
        &self,
        plan: rizzdb_lsm::CompactionPlan,
        config: &CompactionConfig,
        task: bool,
    ) -> Result<Option<ActiveCompaction>> {
        // One source of the block settings: the flush's options (code review of item 2a).
        // Use the current schema's format (outputs hold at most their inputs' slots),
        // and the data removal of dropped columns: a slot whose drop is durable and at or
        // below the plan's horizon (no reader's snapshot predates it) is written `Null`.
        let schema = self.schema();
        let consumer = self
            .env
            .memory
            .register_consumer(rizzdb_core::MemoryClass::MaintenanceRecovery);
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
        let mut cluster_bytes = self.effective_cluster_bytes();
        let input_runs = plan.inputs.len().saturating_add(plan.overlaps.len());
        let cursor_bytes =
            (input_runs as u64).saturating_mul((self.config.block_bytes as u64).min(64 << 10));
        let min_cluster = (self.config.block_bytes as u64).max(16 << 10);
        if matches!(o.format, rizzdb_lsm::colblock::BlockFormat::Columns(_))
            && plan.kind != CompactionKind::TrivialMove
        {
            let input_bytes = plan
                .inputs
                .iter()
                .chain(plan.overlaps.iter())
                .map(|r| r.run().file.len)
                .fold(0u64, u64::saturating_add);
            let input_bound = input_bytes.saturating_mul(2).max(min_cluster);
            cluster_bytes = cluster_bytes
                .min(usize::try_from(input_bound).unwrap_or(usize::MAX))
                .max(1);
            cluster_bytes =
                self.shrink_column_cluster_for_headroom(cluster_bytes, min_cluster, cursor_bytes);
        }
        let guard = if plan.kind == CompactionKind::TrivialMove {
            rizzdb_core::MemoryGuard::empty(
                self.env.memory.clone(),
                rizzdb_core::MemoryClass::MaintenanceRecovery,
            )
        } else {
            let output_bytes = match o.format {
                rizzdb_lsm::colblock::BlockFormat::Columns(_) => cluster_bytes as u64,
                rizzdb_lsm::colblock::BlockFormat::Entries => {
                    (self.config.block_bytes as u64).saturating_mul(4)
                }
            };
            let reserve_bytes = cursor_bytes.saturating_add(output_bytes);
            if let Some(g) = self
                .env
                .memory
                .try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, reserve_bytes)
            {
                g
            } else {
                let rem = self
                    .env
                    .memory
                    .remaining(rizzdb_core::MemoryClass::MaintenanceRecovery);
                let share = self
                    .env
                    .memory
                    .share(rizzdb_core::MemoryClass::MaintenanceRecovery);
                let headroom = if share == u64::MAX {
                    0
                } else {
                    (share / 8).min(512 << 10)
                };
                let avail_rem =
                    if rem.saturating_sub(headroom) >= cursor_bytes.saturating_add(16 << 10) {
                        rem.saturating_sub(headroom)
                    } else {
                        rem
                    };
                let shrunk_cluster = avail_rem
                    .saturating_sub(cursor_bytes)
                    .min(cluster_bytes as u64);
                if matches!(o.format, rizzdb_lsm::colblock::BlockFormat::Columns(_))
                    && shrunk_cluster >= (16 << 10)
                    && let Some(g) = self.env.memory.try_reserve(
                        rizzdb_core::MemoryClass::MaintenanceRecovery,
                        cursor_bytes.saturating_add(shrunk_cluster),
                    )
                {
                    cluster_bytes = usize::try_from(shrunk_cluster).unwrap_or(cluster_bytes);
                    g
                } else if self.env.memory.fail_allocations() {
                    return Err(self.env.memory.budget_exceeded_error(
                        rizzdb_core::MemoryClass::MaintenanceRecovery,
                        reserve_bytes,
                    ));
                } else if task
                    && consumer.active_consumers() > 1
                    && self
                        .env
                        .memory
                        .used(rizzdb_core::MemoryClass::MaintenanceRecovery)
                        > 0
                {
                    return Ok(None);
                } else {
                    cluster_bytes = cluster_bytes.clamp(1, 16 << 10);
                    let min_output = match o.format {
                        rizzdb_lsm::colblock::BlockFormat::Columns(_) => cluster_bytes as u64,
                        rizzdb_lsm::colblock::BlockFormat::Entries => {
                            (self.config.block_bytes as u64).saturating_mul(4)
                        }
                    };
                    // mem-mandatory: sole compaction minimum working set when MaintenanceRecovery share is smaller than one merge frame
                    self.env.memory.reserve_mandatory(
                        rizzdb_core::MemoryClass::MaintenanceRecovery,
                        cursor_bytes.saturating_add(min_output),
                    )
                }
            }
        };
        let job = Compaction::new(plan, config)
            .with_format(o.format, self.group_bounds())
            .with_cluster_bytes(cluster_bytes)
            .with_nulled(nulled);
        Ok(Some(ActiveCompaction {
            job,
            _guard: guard,
            _consumer: consumer,
        }))
    }

    /// The compaction state of `tree` (added at its first use).
    pub(super) fn compaction_state(
        &self,
        tree: Tree,
    ) -> std::sync::Arc<
        rizzdb_sync::locks::RankedEngineMutex<CompactionState, { rank::STORAGE_MAINT }>,
    > {
        self.compaction
            .lock()
            .entry(tree)
            .or_insert_with(|| {
                std::sync::Arc::new(rizzdb_sync::locks::RankedEngineMutex::new(
                    CompactionState::new(self.env.retire.clone()),
                ))
            })
            .clone()
    }

    /// The first `StorageCorrupted` error a compaction of this table met, if any.
    pub fn corruption(&self) -> Option<Error> {
        if !self.any_corrupt.load(Ordering::Acquire) {
            return None;
        }
        self.corrupt.lock().values().next().cloned()
    }

    /// When `tree`'s failed compaction may be retried (clock seam), or `None` after a success.
    pub fn compaction_retry_at(&self, tree: Tree) -> Option<MonoTime> {
        let slot = self.compaction_state(tree);
        let state = slot.lock();
        (state.failures > 0).then_some(state.retry_at)
    }

    /// Non-blocking read of [`Self::compaction_retry_at`] for writer slowdown admission: returns
    /// `None` when a compaction is actively holding `tree`'s mutex.
    pub fn try_compaction_retry_at(&self, tree: Tree) -> Option<MonoTime> {
        let slot = self.compaction_state(tree);
        let state = slot.try_lock()?;
        (state.failures > 0).then_some(state.retry_at)
    }

    /// Whether `tree` has a compaction job in memory (picked, not yet installed or retired).
    pub fn compaction_in_progress(&self, tree: Tree) -> bool {
        let slot = self.compaction_state(tree);
        slot.lock().job.is_some()
    }

    /// Runs `tree`'s compaction job in memory, if any, to its
    /// install (its remaining steps, bounded by its inputs; no new job is picked).
    ///
    /// # Errors
    ///
    /// The job's errors (its outputs are retired, as in [`Self::compact_step`]).
    pub fn finish_compaction_job(&self, tree: Tree, manifest: &ManifestMutex) -> Result<()> {
        while self.compaction_in_progress(tree) {
            match self.compact_step(tree, manifest, false)? {
                CompactStep::Stepped => {}
                CompactStep::Nothing | CompactStep::Busy | CompactStep::Finished(_) => break,
            }
        }
        Ok(())
    }

    /// Runs one compaction of `tree` to completion (picking one if none is in progress) and
    /// installs it. Compactions wait until the table has an entry and no uninstalled runs.
    /// Returns whether one was installed (a stale install retires its outputs: `false`).
    ///
    /// # Errors
    ///
    /// A read error of an input (`StorageCorrupted`, `Io`), an output's I/O or the install's
    /// errors; the outputs are retired.
    pub fn compact(&self, tree: Tree, manifest: &ManifestMutex) -> Result<bool> {
        loop {
            match self.compact_step(tree, manifest, false)? {
                CompactStep::Nothing | CompactStep::Busy => return Ok(false),
                CompactStep::Stepped => {}
                CompactStep::Finished(installed) => return Ok(installed),
            }
        }
    }

    /// Drains level 0 of the row tree, then rewrites every run of levels 1… once in
    /// place at the current horizon (no trivial moves; outputs split at the run target): the
    /// data of dropped columns leaves the runs (`Engine::lsm_compact_all`). The key tree holds
    /// no row values and is not rewritten.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a table with uninstalled runs or no entry, or a level whose rewrite
    /// stayed stale 16 times; a compaction's error.
    pub fn compact_all(&self, manifest: &ManifestMutex) -> Result<()> {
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
                    let slot = self.compaction_state(tree);
                    let mut state = slot.lock();
                    // A job in progress (a storage task's) runs to its install first: never
                    // overwrite it; the level is planned again after it.
                    if state.job.is_none() {
                        let root = self.load();
                        let h = Timestamp::new(self.lower.load(Ordering::Acquire));
                        let Some(plan) =
                            rizzdb_lsm::Picker::rewrite(root.version.tree(tree), level, h, |r| {
                                pending.contains(&r.id())
                            })
                        else {
                            break; // the pending runs left the level (moved or merged)
                        };
                        if root.uninstalled > 0 || self.durability.lock().component.is_none() {
                            return Err(Error::Unsupported {
                                message: "rewrite of a table with uninstalled runs or no entry"
                                    .to_owned(),
                            });
                        }
                        state.job = self.try_compaction(plan, &self.config.compaction(), false)?;
                    }
                }
                self.compact(tree, manifest)?;
                // A corrupt tree compacts nothing: report it, and drop the planned job.
                if let Some(e) = self.corruption() {
                    if let Some(mut active) = self.compaction_state(tree).lock().job.take() {
                        self.retire(active.job.take_files());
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
    pub fn compact_level0(&self, tree: Tree, manifest: &ManifestMutex) -> Result<bool> {
        let mut installed = false;
        for _ in 0..64 {
            {
                if matches!(tree, Tree::Index(_)) && self.load().version.get(tree).is_none() {
                    return Ok(installed);
                }
                let slot = self.compaction_state(tree);
                let mut state = slot.lock();
                if state.job.is_none() {
                    let root = self.load();
                    let h = Timestamp::new(self.lower.load(Ordering::Acquire));
                    let Some(levels) = root.version.get(tree) else {
                        drop(root);
                        drop(state);
                        self.compaction.lock().remove(&tree);
                        return Ok(installed);
                    };
                    let Some(mut plan) = Picker::level0(levels, h) else {
                        return Ok(installed); // level 0 is empty
                    };
                    plan.keep_tombstones = self.index_building(tree);
                    if root.uninstalled > 0 || self.durability.lock().component.is_none() {
                        return Err(Error::Unsupported {
                            message: "level-0 drain of a table with uninstalled runs or no entry"
                                .to_owned(),
                        });
                    }
                    state.job = self.try_compaction(plan, &self.config.compaction(), false)?;
                }
            }
            // The job set above, or one in progress (a storage task's): run it to its install.
            installed |= self.compact(tree, manifest)?;
        }
        Err(Error::Unsupported {
            message: "level 0 not drained after 64 compactions".to_owned(),
        })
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
    pub fn compact_step(
        &self,
        tree: Tree,
        manifest: &ManifestMutex,
        task: bool,
    ) -> Result<CompactStep> {
        if matches!(tree, Tree::Index(_)) && self.load().version.get(tree).is_none() {
            return Ok(CompactStep::Nothing);
        }
        let slot = self.compaction_state(tree);
        let mut state = if task {
            let Some(g) = slot.try_lock() else {
                return Ok(CompactStep::Busy);
            };
            g
        } else {
            slot.lock()
        };
        if matches!(tree, Tree::Index(_)) && self.load().version.get(tree).is_none() {
            if let Some(mut active) = state.job.take() {
                self.retire(active.job.take_files());
            }
            drop(state);
            self.compaction.lock().remove(&tree);
            return Ok(CompactStep::Nothing);
        }
        if self.corrupt.lock().contains_key(&tree) {
            return Ok(CompactStep::Nothing);
        }
        if task && state.failures > 0 && self.env.clock.now() < state.retry_at {
            return Ok(CompactStep::Nothing);
        }
        let config = self.config.compaction();
        if state.job.is_none() {
            let root = self.load();
            if root.uninstalled > 0 || self.durability.lock().component.is_none() {
                return Ok(CompactStep::Nothing);
            }
            let h = Timestamp::new(self.lower.load(Ordering::Acquire));
            let Some(levels) = root.version.get(tree).cloned() else {
                drop(root);
                drop(state);
                self.compaction.lock().remove(&tree);
                return Ok(CompactStep::Nothing);
            };
            // Work item 9: writes since the last flush suppress level-0 push-downs, per tree:
            // only entries of this tree's part of the memtables (active or frozen) flush into
            // its level 0 (code review of item 9, M1: update-only traffic gives the key tree no
            // flush, so its level-0 tombstones must still be pushed down).
            let traffic = Self::tree_traffic(&root, tree);
            drop(root);
            let activity = self.tree_activity(tree, traffic, state.idle_push_at);
            // docs/internals/indexes-and-segments.md: a building index tree reserves its last level and
            // keeps its tombstones.
            let building = self.index_building(tree);
            let Some(plan) = state
                .picker
                .pick_rules(&levels, h, &config, activity, building)
            else {
                return Ok(CompactStep::Nothing);
            };
            match self.try_compaction(plan, &config, task) {
                Ok(Some(active)) => state.job = Some(active),
                Ok(None) => return Ok(CompactStep::Busy),
                Err(e) => {
                    state.failures = state.failures.saturating_add(1);
                    state.retry_at =
                        retry_after(self.env.clock.now(), self.env.backoff, state.failures);
                    return Err(e);
                }
            }
        }
        let active = state.job.as_mut().expect("set above");
        if !active.job.is_done() {
            if let Err(e) = active
                .job
                .step(&*self.env.vfs, &mut || Self::allocate(manifest))
            {
                let mut active = state.job.take().expect("in progress");
                self.retire(active.job.take_files());
                if matches!(tree, Tree::Index(_)) && self.load().version.get(tree).is_none() {
                    drop(state);
                    self.compaction.lock().remove(&tree);
                    return Ok(CompactStep::Nothing);
                }
                if matches!(e, Error::StorageCorrupted(_)) {
                    self.corrupt.lock().insert(tree, e.clone());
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
            if !active.job.is_done() {
                return Ok(CompactStep::Stepped);
            }
        }
        let active = state.job.take().expect("done");
        let job = active.job;
        // docs/internals/storage-and-wal.md: a push-down from level 0 that rewrites is an idle one (the picker
        // allows no other); its install moves the cost limit's mark.
        let idle_push = job.plan().level == 0 && job.plan().kind == CompactionKind::PushDown;
        let written = job.bytes_written();
        match self.install_compaction(tree, manifest, job) {
            Ok(installed) => {
                if installed && idle_push {
                    state.idle_push_at = self.env.wal_position();
                    // Spec note 70: the push-down consumes an explicit checkpoint's mark.
                    self.flush_marks.lock().explicit.remove(&tree);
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
    pub(super) fn install_compaction(
        &self,
        tree: Tree,
        manifest: &ManifestMutex,
        mut job: Compaction,
    ) -> Result<bool> {
        rizzdb_sync::locks::assert_held(rank::STORAGE_MAINT, "LsmAuthority::install_compaction");
        if matches!(tree, Tree::Index(_)) && self.load().version.get(tree).is_none() {
            self.retire(job.take_files());
            return Ok(false);
        }
        let (kind, level) = (job.plan().kind, job.plan().level);
        let out = job.finish();
        let files = out.files;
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
                        let opened: FxSet<FileId> = handles.iter().map(|h| h.id()).collect();
                        self.retire(files.iter().copied().filter(|f| !opened.contains(f)));
                        return Err(e);
                    }
                }
            }
        }
        let mut m = lock_manifest(manifest);
        let current = match m.current().tables.get(&id) {
            Some(TableComponent::Lsm(e)) => e.clone(),
            _ => return Ok(false),
        };
        if matches!(tree, Tree::Index(_)) && current.tree(tree.kind()).is_none() {
            return Ok(false);
        }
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
}
